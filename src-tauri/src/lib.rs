mod catalog;
mod chat;
mod cluster;
mod detect;
mod download;
mod engine;
mod hub;
mod lifetime;
mod proxy;
mod recipe;
mod uninstall;
mod update;
mod vllm;

use catalog::{Catalog, Model, Recipe, RemoteFile};
use serde::Serialize;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tokio::io::{AsyncBufReadExt, BufReader};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Que los procesos hijos no abran una consola en Windows.
pub(crate) fn no_console_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

/// Qué modelo y en qué equipo: va en cada estado activo para que la interfaz sepa de cuál se trata
/// (por ejemplo tras recargar la ventana, o si el embajador mira otro modelo mientras este corre).
#[derive(Debug, Clone, Serialize)]
struct Job {
    hardware_id: String,
    model_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum Status {
    Idle,
    Downloading {
        #[serde(flatten)]
        job: Job,
        label: String,
        step: usize,
        steps: usize,
        downloaded: u64,
        total: u64,
    },
    /// Instalar el motor: llama.cpp descomprimido, o en una receta en contenedor bajar su imagen y construirla.
    /// `label`: qué se está haciendo, si no es lo de siempre (descomprimir llama.cpp).
    Extracting {
        #[serde(flatten)]
        job: Job,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// `label`: solo si no es el arranque de siempre (el segundo intento, sin flash attention).
    Starting {
        #[serde(flatten)]
        job: Job,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// `lan_url`: the endpoint for other devices, when the server listens on the network.
    Ready {
        #[serde(flatten)]
        job: Job,
        url: String,
        api_url: String,
        api_key: String,
        lan_url: Option<String>,
    },
    /// `job`: el modelo que falló, si el error es de uno concreto.
    Error {
        message: String,
        #[serde(flatten)]
        job: Option<Job>,
    },
}

#[derive(Default)]
struct Inner {
    busy: bool,
    /// Sube con cada arranque: el vigilante de un servidor anterior no debe hablar por el nuevo.
    generation: u64,
    child: Option<tokio::process::Child>,
    /// GB10 ×2: el otro equipo con el servidor RPC encendido y la sesión SSH que lo mantiene vivo.
    peer: Option<std::net::Ipv4Addr>,
    worker: Option<std::process::Child>,
    /// Receta en contenedor: los contenedores no son hijos de la app, los para este stop.sh.
    stop_script: Option<PathBuf>,
    status: Option<Status>,
    logs: VecDeque<String>,
}

#[derive(Default)]
struct AppState {
    inner: Arc<Mutex<Inner>>,
    cancel: Arc<AtomicBool>,
}

impl AppState {
    fn kill_now(&self) {
        kill_now(&self.inner);
    }
}

/// Para el servidor y todo lo suyo. Con contenedores tarda unos segundos (stop.sh): fuera del hilo de la interfaz.
fn kill_now(inner: &Mutex<Inner>) {
    let (peer, stop) = {
        let mut g = inner.lock().unwrap();
        let container = g.stop_script.is_some();
        if let Some(mut child) = g.child.take() {
            if let (true, Some(pid)) = (container, child.id()) {
                lifetime::kill_group(pid);
            }
            let _ = child.start_kill();
        }
        if let Some(mut w) = g.worker.take() {
            let _ = w.kill();
            let _ = w.wait();
        }
        (g.peer.take(), g.stop_script.take())
    };
    if let Some(peer) = peer {
        cluster::stop_worker(peer);
    }
    if let Some(stop) = stop {
        let _ = std::process::Command::new("bash").arg(&stop).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

async fn kill_in_background(inner: Arc<Mutex<Inner>>) {
    let _ = tauri::async_runtime::spawn_blocking(move || kill_now(&inner)).await;
}

fn emit_status(app: &AppHandle, inner: &Mutex<Inner>, status: Status) {
    let was_ready = matches!(inner.lock().unwrap().status.replace(status.clone()), Some(Status::Ready { .. }));
    // El chat es de ese servidor: si se para, se cae o se arranca otro modelo, su ventana (y el proxy de vLLM o
    // TensorFold) ya no sirve.
    if was_ready && !matches!(status, Status::Ready { .. }) {
        chat::close_all(app);
        proxy::stop();
    }
    let _ = app.emit("status", status);
}

fn push_log(app: &AppHandle, inner: &Mutex<Inner>, line: String) {
    {
        let mut g = inner.lock().unwrap();
        if g.logs.len() >= 400 {
            g.logs.pop_front();
        }
        g.logs.push_back(line.clone());
    }
    let _ = app.emit("log", line);
}

fn data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path().app_local_data_dir().map_err(|e| e.to_string())
}

/// Clave del servidor local: se genera una vez y se reutiliza, para que Hermes
/// y otros clientes no tengan que reconfigurarse en cada arranque.
fn api_key_file(root: &Path) -> Result<(String, PathBuf), String> {
    let path = root.join("api-key.txt");
    if let Ok(saved) = std::fs::read_to_string(&path) {
        let key = saved.trim();
        if key.starts_with("sk-local-") && key.len() >= 40 {
            return Ok((key.to_string(), path));
        }
    }
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| format!("Could not create an API key: {e}"))?;
    let key = format!("sk-local-{}", hex::encode(bytes));
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    std::fs::write(&path, format!("{key}
")).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((key, path))
}

fn model_dir(root: &Path, model: &Model) -> PathBuf {
    root.join("models").join(&model.id)
}

fn model_downloaded(root: &Path, model: &Model, hardware_id: &str) -> bool {
    let dir = model_dir(root, model);
    model.downloads_for(hardware_id).iter().all(|f| download::is_verified(f, &dir.join(f.file_name())))
}

#[tauri::command]
fn get_catalog() -> Result<Catalog, String> {
    catalog::get().cloned()
}

#[tauri::command]
async fn detect_system() -> Result<detect::System, String> {
    let c = catalog::get()?;
    tauri::async_runtime::spawn_blocking(move || detect::detect(c)).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn downloaded_models(app: AppHandle) -> Result<Vec<String>, String> {
    let root = data_dir(&app)?;
    // "modelo@equipo": cada receta puede usar otra cuantización (otros archivos).
    let mut out = Vec::new();
    for m in &catalog::get()?.models {
        // Los de vLLM y TensorFold viven en la caché de Hugging Face de cada GB10: los revisa check_cluster.
        for hw in m.recipes.keys().filter(|hw| !m.in_container(hw) && model_downloaded(&root, m, hw)) {
            out.push(format!("{}@{hw}", m.id));
        }
    }
    Ok(out)
}

/// vLLM o TensorFold: ¿está el equipo (o las dos GB10) listo para esta receta? Solo mira, no cambia nada.
#[tauri::command]
async fn check_cluster(hardware_id: String, model_id: String) -> Result<Vec<vllm::Check>, String> {
    let cat = catalog::get()?;
    let model = cat.model(&model_id).ok_or("Unknown model")?;
    let hardware = cat.hardware(&hardware_id).ok_or("Unknown hardware")?;
    let target = vllm::target_for(model, hardware).ok_or("This recipe does not run in a container.")?;
    tauri::async_runtime::spawn_blocking(move || vllm::verify(&target)).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn current_status(state: State<'_, AppState>) -> (Status, Vec<String>) {
    let g = state.inner.lock().unwrap();
    (g.status.clone().unwrap_or(Status::Idle), g.logs.iter().cloned().collect())
}

#[tauri::command]
fn cancel(state: State<'_, AppState>) {
    state.cancel.store(true, Ordering::Relaxed);
}

#[tauri::command]
async fn stop_model(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    // Si todavía hay una tarea en marcha (descarga, arranque), que también se detenga.
    state.cancel.store(true, Ordering::Relaxed);
    kill_in_background(state.inner.clone()).await;
    emit_status(&app, &state.inner, Status::Idle);
    Ok(())
}

#[tauri::command]
async fn start_model(app: AppHandle, state: State<'_, AppState>, hardware_id: String, model_id: String, lan: bool) -> Result<(), String> {
    {
        let mut g = state.inner.lock().unwrap();
        if g.busy {
            return Err("A task is already running.".into());
        }
        g.busy = true;
        g.generation += 1;
        g.logs.clear();
    }
    kill_in_background(state.inner.clone()).await;
    state.cancel.store(false, Ordering::Relaxed);

    let inner = state.inner.clone();
    let job = Job { hardware_id, model_id };
    let result = run_job(&app, &inner, &state.cancel, &job, lan).await;
    inner.lock().unwrap().busy = false;
    if let Err(message) = &result {
        kill_in_background(inner.clone()).await;
        // Cancelar no es un error: se vuelve a "listo para arrancar". Lo descargado se queda y se reanuda.
        let status = if message == "cancelled" { Status::Idle } else { Status::Error { message: message.clone(), job: Some(job) } };
        emit_status(&app, &inner, status);
    }
    result
}

async fn run_job(app: &AppHandle, inner: &Arc<Mutex<Inner>>, cancel: &AtomicBool, job: &Job, lan: bool) -> Result<(), String> {
    let (hardware_id, model_id) = (job.hardware_id.as_str(), job.model_id.as_str());
    let cat = catalog::get()?;
    let (os, arch) = (detect::current_os(), detect::current_arch());
    let hw = cat.hardware(hardware_id).ok_or("Unknown hardware")?;
    if !hw.os.iter().any(|o| o == os) || !hw.arch.iter().any(|a| a == arch) {
        return Err(format!("{} does not run on this system ({os}/{arch}).", hw.name));
    }
    if !detect::is_detected(hw) {
        return Err(format!("{} was not detected on this machine.", hw.name));
    }
    let model = cat.model(model_id).ok_or("Unknown model")?;
    let recipe = model.recipes.get(hardware_id).ok_or("This model has no recipe for your hardware.")?;
    if recipe.in_container() {
        return run_container(app, inner, cancel, job, model, hw, lan).await;
    }
    let build = cat
        .engine
        .build_for(os, arch, recipe)
        .ok_or_else(|| format!("No engine available for {os}/{arch}."))?;

    let root = data_dir(app)?;
    let engine_version = cat.engine.version_for(build);
    let engine_dir = root.join("engine").join(engine_version);
    let mdir = model_dir(&root, model);
    let client = download::client();

    // Lista de descargas pendientes: motor (si falta) + modelo.
    let need_engine = engine::locate(&engine_dir).is_none();
    let mut queue: Vec<(String, &RemoteFile, PathBuf)> = Vec::new();
    if need_engine {
        let n = build.files.len();
        for (i, f) in build.files.iter().enumerate() {
            queue.push((format!("llama.cpp engine ({}/{n})", i + 1), f, root.join("downloads").join(f.file_name())));
        }
    }
    let files = model.files_for(hardware_id);
    let downloads = model.downloads_for(hardware_id);
    let n = downloads.len();
    for (i, f) in downloads.into_iter().enumerate() {
        let label = if n > 1 { format!("{} ({}/{n})", model.name, i + 1) } else { model.name.clone() };
        queue.push((label, f, mdir.join(f.file_name())));
    }

    let steps = queue.len();
    for (step, (label, file, dest)) in queue.iter().enumerate() {
        let (app2, inner2, job2, label2, total) = (app.clone(), inner.clone(), job.clone(), label.clone(), file.size);
        let on_bytes = move |downloaded: u64| {
            let status = Status::Downloading { job: job2.clone(), label: label2.clone(), step: step + 1, steps, downloaded, total };
            emit_status(&app2, &inner2, status);
        };
        download::fetch(&client, file, dest, download::Progress { cancel, on_bytes: &on_bytes }).await?;
    }

    if need_engine {
        emit_status(app, inner, Status::Extracting { job: job.clone(), label: None });
        let archives: Vec<PathBuf> = build.files.iter().map(|f| root.join("downloads").join(f.file_name())).collect();
        let dir = engine_dir.clone();
        tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
            let _ = std::fs::remove_dir_all(&dir);
            for a in &archives {
                engine::extract(a, &dir)?;
            }
            engine::mark_ready(&dir)?;
            for a in &archives {
                let _ = std::fs::remove_file(a);
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    let eng = engine::locate(&engine_dir).ok_or("llama-server was not found after installing the engine.")?;

    emit_status(app, inner, Status::Starting { job: job.clone(), label: None });

    // GB10 ×2: la otra GB10 presta su memoria por el cable directo.
    let mut rpc = Vec::new();
    if hw.units > 1 {
        let (dir, server, libs, version) = (engine_dir.clone(), eng.server.clone(), eng.lib_dirs.clone(), engine_version.to_string());
        let (peer, ssh_ok) = tauri::async_runtime::spawn_blocking(cluster::peer)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("The second GB10 was not found on the direct cable.")?;
        if !ssh_ok {
            return Err(format!("The second GB10 ({peer}) refused passwordless SSH. The cluster setup in NVIDIA Sync turns it on."));
        }
        // Antes de arrancarlo, para que un error o Cancel lo paren también.
        inner.lock().unwrap().peer = Some(peer);
        let worker = tauri::async_runtime::spawn_blocking(move || cluster::start_worker(peer, &dir, &server, &libs, &version))
            .await
            .map_err(|e| e.to_string())??;
        inner.lock().unwrap().worker = Some(worker);
        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        push_log(app, inner, format!("Second GB10 ready at {peer}:{}", cluster::RPC_PORT));
        rpc = vec!["--rpc".to_string(), format!("{peer}:{}", cluster::RPC_PORT)];
    }
    // On the network (0.0.0.0) other devices can connect, e.g. Hermes on another PC; the API key is always required.
    let host = if lan { "0.0.0.0" } else { "127.0.0.1" };

    // La clave va en un archivo, no en la línea de comandos, para que no se vea en la lista de procesos.
    let (api_key, key_path) = api_key_file(&root)?;
    let lib_var = if cfg!(windows) { "PATH" } else { "LD_LIBRARY_PATH" };
    let mut paths = eng.lib_dirs.clone();
    if let Some(existing) = std::env::var_os(lib_var) {
        paths.extend(std::env::split_paths(&existing));
    }
    let lib_path = std::env::join_paths(paths).map_err(|e| e.to_string())?;

    // Una vuelta, o dos si without_flash_attn pide otro intento: la segunda ya no lleva flash attention, y de ahí no pasa.
    let mut recipe = recipe.clone();
    loop {
        let port = (8080..8200)
            .find(|p| std::net::TcpListener::bind((host, *p)).is_ok())
            .ok_or("No free ports.")?;
        let mut cmd = tokio::process::Command::new(&eng.server);
        cmd.arg("-m")
            .arg(mdir.join(files[0].file_name()))
            .args(["--host", host, "--port", &port.to_string(), "--jinja", "--alias", &model.id])
            .arg("--api-key-file")
            .arg(&key_path)
            .args(recipe.to_args())
            .args(&rpc)
            .args(model.mtp_draft_for(hardware_id).map(|d| ["-md".into(), mdir.join(d.file_name()).into_os_string()]).into_iter().flatten())
            .args(model.mmproj_for(hardware_id).map(|p| ["--mmproj".into(), mdir.join(p.file_name()).into_os_string()]).into_iter().flatten())
            .current_dir(eng.server.parent().unwrap_or(&root))
            .env(lib_var, &lib_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        lifetime::die_with_parent(&mut cmd);

        push_log(app, inner, format!("> {} {:?}", eng.server.display(), cmd.as_std().get_args().collect::<Vec<_>>()));
        let child = cmd.spawn().map_err(|e| format!("Could not start llama-server: {e}"))?;
        let Err(failed) = serve(app, inner, cancel, child, port, job, api_key.clone(), lan, "llama-server").await else {
            return Ok(());
        };
        let Some(retry) = without_flash_attn(os, &recipe, cancel.load(Ordering::Relaxed), failed.exit_code) else {
            return Err(failed.message);
        };
        push_log(app, inner, format!("{} Starting it once more with flash attention off (-fa off).", failed.message));
        let label = Some("It crashed while starting. Trying once more with flash attention off…".into());
        emit_status(app, inner, Status::Starting { job: job.clone(), label });
        recipe = retry;
    }
}

/// Windows: con flash attention y un contexto largo, llama-server puede caerse al arrancar en algunas GPU
/// (ggml-org/llama.cpp#35599). La receta para el único segundo intento, igual pero sin flash attention, o None si no
/// toca: otro sistema, ya iba sin ella, el usuario lo paró, o no fue una caída.
fn without_flash_attn(os: &str, recipe: &Recipe, stopped: bool, exit_code: Option<i32>) -> Option<Recipe> {
    let retry = os == "windows" && recipe.flash_attn.unwrap_or(true) && !stopped && exit_code.is_some_and(windows_crash);
    retry.then(|| Recipe { flash_attn: Some(false), ..recipe.clone() })
}

/// ¿Es el código de un proceso que se cayó en Windows? Una caída termina con el código de su excepción (0xC0000005,
/// 0xC0000409…: negativo como i32), o con 3 si abort() no la lanza. llama-server sale con 1 cuando el error es suyo
/// (falta un archivo, puerto ocupado, argumento malo), y tampoco cuentan los de Windows al no poder cargar el programa
/// (falta una DLL) ni Ctrl+C: nada de eso se arregla sin flash attention.
fn windows_crash(code: i32) -> bool {
    const NOT_A_CRASH: [u32; 5] = [0xC000_007B, 0xC000_0135, 0xC000_0139, 0xC000_0142, 0xC000_013A];
    code == 3 || (code < 0 && !NOT_A_CRASH.contains(&(code as u32)))
}

/// Recetas en contenedor (vLLM en la T2, TensorFold en las dos GB10): la app revisa el equipo, deja los scripts de
/// la receta en su carpeta de trabajo y lanza run.sh, que levanta los contenedores y se queda mostrando su log.
async fn run_container(
    app: &AppHandle,
    inner: &Arc<Mutex<Inner>>,
    cancel: &AtomicBool,
    job: &Job,
    model: &Model,
    hw: &catalog::Hardware,
    lan: bool,
) -> Result<(), String> {
    let recipe = &model.recipes[&hw.id];
    let (engine, folder) = match (&recipe.vllm, &recipe.tensorfold) {
        (Some(v), _) => ("vllm", v.recipe.clone().ok_or("This model has no recipe for your hardware.")?),
        (_, Some(t)) => ("tensorfold", t.recipe.clone()),
        _ => return Err("This model has no recipe for your hardware.".into()),
    };
    let target = vllm::target_for(model, hw).ok_or("This model has no recipe for your hardware.")?;
    // Un equipo solo: lo que falte (pesos, imagen del motor) lo baja la app, como con los modelos de llama.cpp.
    if let (true, true, Some(v)) = (cfg!(target_os = "linux"), target.single(), &recipe.vllm) {
        prepare_container(app, inner, cancel, job, model, v, &folder).await?;
    }
    emit_status(app, inner, Status::Starting { job: job.clone(), label: None });

    // Lo mismo que antes se veía como lista: imagen, pesos y memoria. El primer fallo es el mensaje.
    let checks = tauri::async_runtime::spawn_blocking(move || vllm::verify(&target)).await.map_err(|e| e.to_string())?;
    for c in &checks {
        push_log(app, inner, format!("{} {}: {}", if c.state == vllm::State::Ok { "✓" } else { "✕" }, c.label, c.detail));
    }
    if let Some(c) = checks.iter().find(|c| c.state != vllm::State::Ok) {
        return Err(format!("{}: {}", c.label, c.detail));
    }
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }

    let dir = recipe::install(engine, &folder)?;
    inner.lock().unwrap().stop_script = Some(dir.join("stop.sh"));
    let host = if lan { "0.0.0.0" } else { "127.0.0.1" };
    let port = (8080..8200)
        .find(|p| std::net::TcpListener::bind((host, *p)).is_ok())
        .ok_or("No free ports.")?;
    let (api_key, key_path) = api_key_file(&data_dir(app)?)?;
    let mut cmd = tokio::process::Command::new("bash");
    cmd.arg(dir.join("run.sh"))
        .current_dir(&dir)
        .env("HOST", host)
        .env("PORT", port.to_string())
        .env("API_KEY_FILE", &key_path)
        .env("SERVED_NAME", &model.id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    lifetime::die_with_parent(&mut cmd);
    lifetime::own_group(&mut cmd);

    push_log(app, inner, format!("> {} (port {port})", dir.join("run.sh").display()));
    let child = cmd.spawn().map_err(|e| format!("Could not start the model: {e}"))?;
    serve(app, inner, cancel, child, port, job, api_key, lan, "The model server").await.map_err(|e| e.message)
}

/// Receta en contenedor en un equipo solo: deja los pesos en la caché de Hugging Face (con su barra de progreso),
/// baja la imagen del motor y, si la receta trae build.sh, construye la suya. Lo que ya esté se salta.
async fn prepare_container(
    app: &AppHandle,
    inner: &Arc<Mutex<Inner>>,
    cancel: &AtomicBool,
    job: &Job,
    model: &Model,
    v: &catalog::Vllm,
    folder: &str,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(vllm::docker_ready).await.map_err(|e| e.to_string())??;

    let hub = hub::hub_dir().ok_or("HOME is not set.")?;
    let client = download::client();
    // Los pesos y, si la receta lo trae, su borrador de otro repo: cada uno en su carpeta de la caché.
    let mut repos = vec![(v.repo.as_str(), v.revision.as_str(), v.include.as_deref(), model.name.clone())];
    if let Some(d) = &v.draft {
        repos.push((d.repo.as_str(), d.revision.as_str(), None, format!("{} (draft model)", model.name)));
    }
    for (repo, revision, include, name) in repos {
        let files = hub::list(&client, hub::HUGGING_FACE, repo, revision, include).await?;
        let missing: Vec<&hub::HubFile> = files.iter().filter(|f| !hub::present(&hub, repo, revision, f)).collect();
        if missing.is_empty() {
            continue;
        }
        let need = hub::bytes_missing(&hub, repo, &missing);
        // Con un margen: el disco lleno a mitad de 160 GB deja el equipo sin espacio y la descarga sin terminar.
        if let Some(free) = hub::free_space(&hub).filter(|free| *free < need.saturating_add(1 << 30)) {
            let gb = |b: u64| b.div_ceil(1_000_000_000);
            return Err(format!(
                "Not enough disk space for {}: it needs {} GB more in {} and {} GB are free.",
                model.name,
                gb(need),
                hub.display(),
                gb(free)
            ));
        }
        push_log(app, inner, format!("Downloading {} files of {} @ {} into {}", missing.len(), repo, &revision[..7], hub.display()));
        // Una sola barra para todos los archivos de un repo: el total es el modelo entero.
        let total: u64 = missing.iter().map(|f| f.size).sum();
        let (steps, mut before) = (missing.len(), 0u64);
        for (step, f) in missing.iter().enumerate() {
            let (app2, inner2, job2, label) = (app.clone(), inner.clone(), job.clone(), name.clone());
            let on_bytes = move |done: u64| {
                let status = Status::Downloading { job: job2.clone(), label: label.clone(), step: step + 1, steps, downloaded: before + done, total };
                emit_status(&app2, &inner2, status);
            };
            hub::fetch(&client, hub::HUGGING_FACE, &hub, repo, revision, f, download::Progress { cancel, on_bytes: &on_bytes }).await?;
            before += f.size;
        }
    }

    let label = Some(format!("Setting up the {} engine (first time only, a few minutes)…", v.engine_name()));
    let target = vllm::Target::from(v);
    if !tauri::async_runtime::spawn_blocking(move || vllm::image_present(&target)).await.map_err(|e| e.to_string())? {
        emit_status(app, inner, Status::Extracting { job: job.clone(), label: label.clone() });
        push_log(app, inner, format!("> docker pull {}", v.image));
        let mut cmd = tokio::process::Command::new("docker");
        cmd.args(["pull", &v.image]);
        run_logged(app, inner, cancel, cmd).await.map_err(|e| step_error(e, format!("Could not download the engine image {}", v.image)))?;
    }
    let dir = recipe::install("vllm", folder)?;
    let build = dir.join("build.sh");
    let built = {
        let build = build.clone();
        move || std::process::Command::new("bash").arg(&build).arg("--check").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    };
    if build.exists() && !tauri::async_runtime::spawn_blocking(built).await.map_err(|e| e.to_string())? {
        emit_status(app, inner, Status::Extracting { job: job.clone(), label });
        let mut cmd = tokio::process::Command::new("bash");
        cmd.arg(&build).current_dir(&dir);
        run_logged(app, inner, cancel, cmd).await.map_err(|e| step_error(e, "Could not build the engine".into()))?;
    }
    Ok(())
}

/// Cancelar no es un fallo del paso: "cancelled" sigue tal cual para que la interfaz vuelva a "listo para arrancar".
fn step_error(e: String, what: String) -> String {
    if e == "cancelled" {
        e
    } else {
        format!("{what} ({e}). Check the server log.")
    }
}

/// Corre un paso de la preparación con su salida en el log del servidor. Cancel lo para (a él y a sus hijos).
async fn run_logged(app: &AppHandle, inner: &Arc<Mutex<Inner>>, cancel: &AtomicBool, mut cmd: tokio::process::Command) -> Result<(), String> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    lifetime::die_with_parent(&mut cmd);
    lifetime::own_group(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let mut pipes = Vec::new();
    for pipe in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|s| Box::new(s) as _)]
        .into_iter()
        .flatten()
    {
        let (app, inner) = (app.clone(), inner.clone());
        pipes.push(tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                push_log(&app, &inner, line);
            }
        }));
    }
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            if let Some(pid) = child.id() {
                lifetime::kill_group(pid);
            }
            let _ = child.kill().await;
            return Err("cancelled".into());
        }
        match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
            Ok(status) => break status.map_err(|e| e.to_string())?,
            Err(_) => continue,
        }
    };
    for p in pipes {
        let _ = p.await;
    }
    if status.success() {
        Ok(())
    } else {
        Err(format!("exited with {status}"))
    }
}

/// Por qué el servidor no llegó a estar listo.
struct StartError {
    message: String,
    /// Su código de salida, si terminó por su cuenta (en Linux, None si lo mató una señal).
    exit_code: Option<i32>,
}

impl From<String> for StartError {
    fn from(message: String) -> Self {
        StartError { message, exit_code: None }
    }
}

/// Lleva el log del servidor a la interfaz, espera a que /health responda y vigila que siga vivo.
#[allow(clippy::too_many_arguments)]
async fn serve(
    app: &AppHandle,
    inner: &Arc<Mutex<Inner>>,
    cancel: &AtomicBool,
    mut child: tokio::process::Child,
    port: u16,
    job: &Job,
    api_key: String,
    lan: bool,
    name: &'static str,
) -> Result<(), StartError> {
    lifetime::bind_to_app(&child);
    for pipe in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|s| Box::new(s) as _)]
        .into_iter()
        .flatten()
    {
        let (app, inner) = (app.clone(), inner.clone());
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(pipe).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                push_log(&app, &inner, line);
            }
        });
    }
    let generation = {
        let mut g = inner.lock().unwrap();
        g.child = Some(child);
        g.generation
    };

    // Esperar a que /health responda o a que el proceso muera. Si se cancela, lo para kill_now.
    let health = format!("http://127.0.0.1:{port}/health");
    let local = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().map_err(|e| e.to_string())?;
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Sin hijo es que otro (Stop, cerrar la app) ya lo paró: no seguir esperando un /health que no llegará.
        if cancel.load(Ordering::Relaxed) || inner.lock().unwrap().child.is_none() {
            return Err("cancelled".to_string().into());
        }
        if let Some(status) = exited(inner) {
            return Err(StartError { message: format!("{name} exited ({status}). Check the server log."), exit_code: status.code() });
        }
        if local.get(&health).bearer_auth(&api_key).send().await.is_ok_and(|r| r.status().is_success()) {
            break;
        }
    }
    let url = format!("http://127.0.0.1:{port}");
    let lan_url = if lan { lan_ip().map(|ip| format!("http://{ip}:{port}/v1")) } else { None };
    emit_status(app, inner, Status::Ready { job: job.clone(), api_url: format!("{url}/v1"), url, api_key, lan_url });

    // Vigilar el proceso: si muere, avisar a la interfaz.
    let (app, inner, job) = (app.clone(), inner.clone(), job.clone());
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            // Mirar y quitar el hijo bajo el mismo candado: entre medias podría entrar un arranque nuevo.
            let code = {
                let mut g = inner.lock().unwrap();
                if g.generation != generation {
                    break;
                }
                let Some(child) = g.child.as_mut() else { break };
                match child.try_wait() {
                    Ok(Some(status)) => {
                        g.child = None;
                        status.to_string()
                    }
                    _ => continue,
                }
            };
            emit_status(&app, &inner, Status::Error { message: format!("{name} exited ({code})."), job: Some(job) });
            break;
        }
    });
    Ok(())
}

/// La IP de este equipo en la red local. Un socket UDP "conectado" solo elige la ruta: no envía nada.
fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// Si el hijo terminó, lo quita del estado y devuelve cómo salió.
fn exited(inner: &Mutex<Inner>) -> Option<std::process::ExitStatus> {
    let mut g = inner.lock().unwrap();
    let status = g.child.as_mut()?.try_wait().ok()??;
    g.child = None;
    Some(status)
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_catalog,
            detect_system,
            downloaded_models,
            current_status,
            check_cluster,
            start_model,
            stop_model,
            cancel,
            chat::open_chat,
            update::check_update,
            update::install_update,
            uninstall::uninstall_info,
            uninstall::uninstall,
            uninstall::quit
        ])
        // Cerrar la ventana principal cierra la app aunque quede un chat abierto (y con ella, el servidor).
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                chat::close_all(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while starting the app")
        .run(|app, event| {
            // Cerrar la app = ya no se quiere inferencia: apagar el servidor.
            if matches!(event, RunEvent::ExitRequested { .. } | RunEvent::Exit) {
                app.state::<AppState>().kill_now();
            }
        });
}

#[cfg(test)]
mod smoke {
    //! Prueba real (descarga ~8 GB): `cargo test -- --ignored --nocapture`
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn engine_and_model_end_to_end() {
        let cat = catalog::get().unwrap();
        let (os, arch) = (detect::current_os(), detect::current_arch());
        let build = cat.engine.builds.iter().find(|b| b.os == os && b.arch == arch && b.version.is_none()).unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("smoke");
        let engine_dir = root.join("engine").join(cat.engine.version_for(build));
        let client = download::client();
        let cancel = AtomicBool::new(false);
        let quiet = |_: u64| {};
        let progress = || download::Progress { cancel: &cancel, on_bytes: &quiet };

        if engine::locate(&engine_dir).is_none() {
            for f in &build.files {
                let dest = root.join("downloads").join(f.file_name());
                download::fetch(&client, f, &dest, progress()).await.unwrap();
                engine::extract(&dest, &engine_dir).unwrap();
            }
            engine::mark_ready(&engine_dir).unwrap();
        }
        let eng = engine::locate(&engine_dir).expect("llama-server");
        println!("server: {}", eng.server.display());

        // El ejemplo más pequeño (~7 GB, 8K de contexto): cabe en cualquier GPU de desarrollo.
        // El primero del catálogo es de 120B y no.
        let model = cat.models.iter().find(|m| m.id == "gemma3-12b").expect("gemma3-12b");
        let hw = "pro-max-gb10";
        let recipe = &model.recipes[hw];
        let files = model.files_for(hw);
        let mdir = model_dir(&root, model);
        for f in model.downloads_for(hw) {
            download::fetch(&client, f, &mdir.join(f.file_name()), progress()).await.unwrap();
        }
        assert!(model_downloaded(&root, model, hw));

        let mut cmd = std::process::Command::new(&eng.server);
        cmd.arg("-m").arg(mdir.join(files[0].file_name()));
        cmd.args(["--host", "127.0.0.1", "--port", "8177", "--jinja"]).args(recipe.to_args());
        if let Some(d) = model.mtp_draft_for(hw) {
            cmd.arg("-md").arg(mdir.join(d.file_name()));
        }
        if let Some(p) = model.mmproj_for(hw) {
            cmd.arg("--mmproj").arg(mdir.join(p.file_name()));
        }
        let lib_var = if cfg!(windows) { "PATH" } else { "LD_LIBRARY_PATH" };
        let mut paths = eng.lib_dirs.clone();
        paths.extend(std::env::split_paths(&std::env::var_os(lib_var).unwrap_or_default()));
        cmd.env(lib_var, std::env::join_paths(paths).unwrap());
        let mut child = cmd.spawn().unwrap();

        let local = reqwest::Client::new();
        let mut ok = false;
        for _ in 0..240 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if local.get("http://127.0.0.1:8177/health").send().await.is_ok_and(|r| r.status().is_success()) {
                ok = true;
                break;
            }
        }
        let reply = local
            .post("http://127.0.0.1:8177/v1/chat/completions")
            .json(&serde_json::json!({"messages":[{"role":"user","content":"Di hola en una palabra."}],"max_tokens":16}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        // Con su lector de imágenes cargado, el servidor (y su página) acepta imágenes.
        let props: serde_json::Value = local.get("http://127.0.0.1:8177/props").send().await.unwrap().json().await.unwrap();
        child.kill().ok();
        child.wait().ok();
        assert!(ok, "health never responded");
        println!("respuesta: {reply}");
        assert_eq!(props["modalities"]["vision"], true, "gemma3-12b reads images");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job() -> Job {
        Job { hardware_id: "pro-max-t2".into(), model_id: "gemma4-12b".into() }
    }

    /// Lo que recibe la interfaz (src/types.ts, `Status`): el modelo va plano junto a cada estado activo.
    #[test]
    fn status_json_matches_the_interface() {
        let ready = Status::Ready { job: job(), url: "u".into(), api_url: "a".into(), api_key: "k".into(), lan_url: None };
        assert_eq!(
            serde_json::to_value(ready).unwrap(),
            json!({"stage": "ready", "hardware_id": "pro-max-t2", "model_id": "gemma4-12b", "url": "u", "api_url": "a", "api_key": "k", "lan_url": null})
        );
        let down = Status::Downloading { job: job(), label: "x".into(), step: 1, steps: 2, downloaded: 3, total: 4 };
        assert_eq!(serde_json::to_value(down).unwrap()["model_id"], "gemma4-12b");
        assert_eq!(serde_json::to_value(Status::Starting { job: job(), label: None }).unwrap(), json!({"stage": "starting", "hardware_id": "pro-max-t2", "model_id": "gemma4-12b"}));
        assert_eq!(serde_json::to_value(Status::Starting { job: job(), label: Some("x".into()) }).unwrap()["label"], "x");
        assert_eq!(serde_json::to_value(Status::Error { message: "m".into(), job: None }).unwrap(), json!({"stage": "error", "message": "m"}));
        assert_eq!(serde_json::to_value(Status::Error { message: "m".into(), job: Some(job()) }).unwrap()["hardware_id"], "pro-max-t2");
        assert_eq!(serde_json::to_value(Status::Idle).unwrap(), json!({"stage": "idle"}));
    }

    /// 0xC0000409, el de ggml-org/llama.cpp#35599.
    const CRASH: Option<i32> = Some(0xC000_0409_u32 as i32);

    /// Una receta de llama.cpp de la T2, con flash attention (lo que hacen todas mientras no digan otra cosa).
    fn flash_recipe() -> Recipe {
        let recipe = catalog::get().unwrap().model("nemochonk-nano").unwrap().recipes["pro-max-t2"].clone();
        assert!(!recipe.in_container() && recipe.flash_attn.unwrap_or(true));
        recipe
    }

    #[test]
    fn a_windows_crash_gets_one_retry_without_flash_attention() {
        let first = flash_recipe();
        let second = without_flash_attn("windows", &first, false, CRASH).expect("one retry");
        // Lo único que cambia es -fa.
        let mut expected = first.to_args();
        let fa = expected.iter().position(|a| a == "-fa").unwrap();
        assert_eq!(expected[fa + 1], "on");
        expected[fa + 1] = "off".into();
        assert_eq!(second.to_args(), expected);
        // Si también se cae, no hay tercero: se muestra el error.
        assert!(without_flash_attn("windows", &second, false, CRASH).is_none());
    }

    #[test]
    fn no_retry_when_flash_attention_was_already_off() {
        let recipe = Recipe { flash_attn: Some(false), ..flash_recipe() };
        assert!(without_flash_attn("windows", &recipe, false, CRASH).is_none());
    }

    #[test]
    fn no_retry_when_the_user_stopped_it() {
        assert!(without_flash_attn("windows", &flash_recipe(), true, CRASH).is_none());
        // Stop quita el hijo antes de que se vea su código.
        assert!(without_flash_attn("windows", &flash_recipe(), false, None).is_none());
    }

    #[test]
    fn no_retry_on_linux() {
        // Una señal no trae código; 134 es abort() visto desde un shell.
        for code in [CRASH, None, Some(134), Some(3), Some(1)] {
            assert!(without_flash_attn("linux", &flash_recipe(), false, code).is_none(), "{code:?}");
        }
    }

    #[test]
    fn only_a_crash_is_retried() {
        for code in [0xC000_0005_u32, 0xC000_0409, 0xC000_001D, 0xE06D_7363, 3] {
            assert!(windows_crash(code as i32), "{code:#x}");
        }
        // Salida normal, error propio de llama-server, DLL que falta o no carga, Ctrl+C.
        for code in [0_u32, 1, 2, 0xC000_0135, 0xC000_0139, 0xC000_0142, 0xC000_007B, 0xC000_013A] {
            assert!(!windows_crash(code as i32), "{code:#x}");
        }
    }

    #[test]
    fn api_key_is_created_once_and_reused() {
        let root = std::env::temp_dir().join(format!("al-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (first, path) = api_key_file(&root).unwrap();
        assert!(first.starts_with("sk-local-") && first.len() == 57);
        assert_eq!(api_key_file(&root).unwrap().0, first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Un archivo dañado se reemplaza por una clave nueva válida.
        std::fs::write(&path, "garbage").unwrap();
        let (fresh, _) = api_key_file(&root).unwrap();
        assert!(fresh.starts_with("sk-local-") && fresh != first);
    }
}
