use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;

use serde::Deserialize;
use serde_json::json;
use runtime::{CompactionConfig, ContentBlock, ConversationMessage, MessageRole, Session};

const MAX_REQUEST_BYTES: usize = 5 * 1024 * 1024;
static SERVER_PORT: Mutex<Option<u16>> = Mutex::new(None);
static WEB_CHAT_SESSIONS: OnceLock<Mutex<HashMap<String, Session>>> = OnceLock::new();

#[derive(Debug, Deserialize)]
struct SaveRequest {
    directory: String,
    filename: String,
    code: String,
    improvements: String,
}

#[derive(Debug, Deserialize)]
struct LoadRequest {
    directory: String,
    filename: String,
}

#[derive(Debug, Deserialize)]
struct DirectoryRequest {
    directory: String,
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    message: String,
    session_id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    openai_api_key: Option<String>,
    anthropic_api_key: Option<String>,
    gemini_api_key: Option<String>,
    xai_api_key: Option<String>,
    kimi_api_key: Option<String>,
    openrouter_api_key: Option<String>,
    nous_api_key: Option<String>,
    openai_base_url: Option<String>,
    gemini_base_url: Option<String>,
    xai_base_url: Option<String>,
    kimi_base_url: Option<String>,
    lean_mode: Option<String>,
    max_turns: Option<u32>,
    token_budget: Option<u32>,
}

fn web_chat_sessions() -> &'static Mutex<HashMap<String, Session>> {
    WEB_CHAT_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn valid_web_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn web_session_id(requested: Option<&str>) -> String {
    requested
        .map(str::trim)
        .filter(|value| valid_web_session_id(value))
        .map(str::to_string)
        .unwrap_or_else(|| Session::new().session_id)
}

fn web_session_prompt(session: &Session, next_message: &str) -> String {
    if session.messages.is_empty() {
        return next_message.to_string();
    }
    let mut prompt = String::from(
        "Continue this same Clawie Web UI session. Earlier session messages follow:\n\n",
    );
    for message in &session.messages {
        let role = match message.role {
            MessageRole::System => "Session summary",
            MessageRole::User => "User",
            MessageRole::Assistant => "Clawie",
            MessageRole::Tool => "Tool",
        };
        for block in &message.blocks {
            if let ContentBlock::Text { text } = block {
                prompt.push_str(role);
                prompt.push_str(": ");
                prompt.push_str(text);
                prompt.push_str("\n\n");
            }
        }
    }
    prompt.push_str("User: ");
    prompt.push_str(next_message);
    prompt
}

fn compact_web_session(session_id: &str) -> io::Result<(usize, usize)> {
    let mut sessions = web_chat_sessions()
        .lock()
        .map_err(|_| io::Error::other("web chat session store is unavailable"))?;
    let session = sessions.entry(session_id.to_string()).or_default();
    let result = runtime::compact_session(
        session,
        CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 0,
        },
    );
    let removed = result.removed_message_count;
    let kept = result.compacted_session.messages.len();
    *session = result.compacted_session;
    Ok((removed, kept))
}

fn web_context_budget(model: Option<&str>) -> usize {
    let model_window = model
        .and_then(api::builtin_model_definition)
        .map_or(128_000, |definition| definition.context_window as usize);
    model_window.min(runtime::auto_compaction_threshold_from_env() as usize)
}

fn prepare_web_chat_prompt(session_id: &str, message: &str) -> io::Result<String> {
    let sessions = web_chat_sessions()
        .lock()
        .map_err(|_| io::Error::other("web chat session store is unavailable"))?;
    Ok(sessions
        .get(session_id)
        .map_or_else(|| message.to_string(), |session| web_session_prompt(session, message)))
}

fn record_web_chat_turn(session_id: &str, user: &str, assistant: &str) -> io::Result<usize> {
    let mut sessions = web_chat_sessions()
        .lock()
        .map_err(|_| io::Error::other("web chat session store is unavailable"))?;
    let session = sessions.entry(session_id.to_string()).or_default();
    session
        .push_user_text(user)
        .map_err(|error| io::Error::other(error.to_string()))?;
    session
        .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
            text: assistant.to_string(),
        }]))
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(runtime::estimate_session_tokens(session))
}

#[derive(Debug, Deserialize)]
struct TestConnectionRequest {
    provider: String,
    api_key: String,
    base_url: Option<String>,
    model: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ProviderModelsRequest {
    provider: String,
    api_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeveloperConnectionRequest {
    directory: String,
    #[serde(default)]
    production: bool,
}

fn integration_workspace(default_output_dir: &Path, requested: &str) -> io::Result<PathBuf> {
    let directory = resolve_output_directory(default_output_dir, requested)?;
    let directory = directory.canonicalize().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot open workspace {}: {error}", directory.display()),
        )
    })?;
    if !directory.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The selected workspace is not a folder.",
        ));
    }
    Ok(directory)
}

fn command_output(program: &str, args: &[&str], directory: &Path) -> io::Result<(bool, String)> {
    let output = Command::new(program)
        .args(args)
        .current_dir(directory)
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
        (false, true) => stdout.trim().to_string(),
        (true, false) => stderr.trim().to_string(),
        (true, true) => String::new(),
    };
    let bounded = if combined.chars().count() > 80_000 {
        let tail: String = combined.chars().rev().take(80_000).collect();
        format!("… earlier output omitted …\n{}", tail.chars().rev().collect::<String>())
    } else {
        combined
    };
    Ok((output.status.success(), bounded))
}

fn developer_connection_status(default_output_dir: &Path, requested: &str) -> io::Result<serde_json::Value> {
    let directory = integration_workspace(default_output_dir, requested)?;

    let (git_repository, _) = command_output(
        "git",
        &["rev-parse", "--is-inside-work-tree"],
        &directory,
    )
    .unwrap_or((false, String::new()));
    let remote = if git_repository {
        command_output("git", &["remote", "get-url", "origin"], &directory)
            .ok()
            .filter(|(ok, _)| *ok)
            .map(|(_, value)| value)
    } else {
        None
    };
    let branch = if git_repository {
        command_output("git", &["branch", "--show-current"], &directory)
            .ok()
            .filter(|(ok, _)| *ok)
            .map(|(_, value)| value)
            .filter(|value| !value.is_empty())
    } else {
        None
    };
    let dirty = git_repository
        && command_output("git", &["status", "--porcelain"], &directory)
            .ok()
            .is_some_and(|(ok, value)| ok && !value.is_empty());
    let github_status = command_output("gh", &["auth", "status", "--active"], &directory);
    let (github_installed, github_connected, github_detail) = match github_status {
        Ok((ok, detail)) => (true, ok, detail),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (
            false,
            false,
            "GitHub CLI is not installed. Install `gh`, then connect again.".to_string(),
        ),
        Err(error) => (true, false, error.to_string()),
    };

    let vercel_status = command_output("vercel", &["whoami"], &directory);
    let (vercel_installed, vercel_connected, vercel_detail) = match vercel_status {
        Ok((ok, detail)) => (true, ok, detail),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (
            false,
            false,
            "Vercel CLI is not installed. Install `vercel`, then connect again.".to_string(),
        ),
        Err(error) => (true, false, error.to_string()),
    };
    let project_file = directory.join(".vercel/project.json");
    let project_id = fs::read_to_string(&project_file)
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|value| value["projectId"].as_str().map(str::to_string));

    Ok(json!({
        "ok": true,
        "directory": directory.display().to_string(),
        "github": {
            "installed": github_installed,
            "connected": github_connected,
            "detail": github_detail,
            "git_repository": git_repository,
            "remote": remote,
            "branch": branch,
            "dirty": dirty,
        },
        "vercel": {
            "installed": vercel_installed,
            "connected": vercel_connected,
            "detail": vercel_detail,
            "linked": project_id.is_some(),
            "project_id": project_id,
        }
    }))
}

fn launch_developer_login(provider: &str, directory: &Path) -> io::Result<String> {
    let (program, check_args, login_command) = match provider {
        "github" => (
            "gh",
            &["--version"][..],
            "gh auth login --web --git-protocol https",
        ),
        "vercel" => ("vercel", &["--version"][..], "vercel login"),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknown developer connection.",
            ));
        }
    };
    command_output(program, check_args, directory).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("The {program} CLI is not installed."),
            )
        } else {
            error
        }
    })?;

    #[cfg(target_os = "macos")]
    {
        let terminal_command = format!(
            "cd {} && {}",
            shell_single_quote(directory.to_string_lossy().as_ref()),
            login_command
        );
        let terminal_command = terminal_command.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            terminal_command
        );
        let output = Command::new("osascript").args(["-e", &script]).output()?;
        if !output.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }
        return Ok(format!(
            "Opened Terminal for {provider} login. Finish authentication there, then press Refresh status."
        ));
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = login_command;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Interactive connection currently opens macOS Terminal and is unavailable on this platform.",
        ))
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn push_workspace_to_github(directory: &Path) -> io::Result<String> {
    let (is_repository, _) = command_output(
        "git",
        &["rev-parse", "--is-inside-work-tree"],
        directory,
    )?;
    if !is_repository {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "The selected workspace is not a Git repository.",
        ));
    }
    let (has_origin, _) = command_output("git", &["remote", "get-url", "origin"], directory)?;
    if !has_origin {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "This repository has no `origin` remote. Add one before pushing.",
        ));
    }
    let (ok, output) = command_output(
        "git",
        &["push", "--set-upstream", "origin", "HEAD"],
        directory,
    )?;
    if ok {
        Ok(if output.is_empty() {
            "Current branch pushed to GitHub.".to_string()
        } else {
            output
        })
    } else {
        Err(io::Error::other(if output.is_empty() {
            "Git push failed.".to_string()
        } else {
            output
        }))
    }
}

fn deploy_workspace_to_vercel(directory: &Path, production: bool) -> io::Result<String> {
    let args = if production {
        &["--prod", "--yes"][..]
    } else {
        &["--yes"][..]
    };
    let (ok, output) = command_output("vercel", args, directory)?;
    if ok {
        Ok(if output.is_empty() {
            "Vercel deployment completed.".to_string()
        } else {
            output
        })
    } else {
        Err(io::Error::other(if output.is_empty() {
            "Vercel deployment failed.".to_string()
        } else {
            output
        }))
    }
}

#[derive(Debug, Deserialize)]
struct UploadRequest {
    directory: String,
    filename: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct InstanceActionRequest {
    pid: u32,
    action: String,
}

#[derive(Debug, Deserialize)]
struct AutomationSaveRequest {
    id: Option<String>,
    name: Option<String>,
    workflow: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct AutomationDeleteRequest {
    id: String,
}

#[derive(Debug, Deserialize)]
struct AutomationRunRequest {
    /// Full workflow document (preferred for unsaved canvas runs).
    workflow: Option<serde_json::Value>,
    /// Saved workflow id (loaded from disk when workflow body omitted).
    id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    openai_api_key: Option<String>,
    anthropic_api_key: Option<String>,
    gemini_api_key: Option<String>,
    xai_api_key: Option<String>,
    kimi_api_key: Option<String>,
    openrouter_api_key: Option<String>,
    nous_api_key: Option<String>,
    openai_base_url: Option<String>,
    gemini_base_url: Option<String>,
    xai_base_url: Option<String>,
    kimi_base_url: Option<String>,
    lean_mode: Option<String>,
    max_turns: Option<u32>,
    token_budget: Option<u32>,
}

pub fn launch() -> Result<(String, PathBuf), Box<dyn std::error::Error>> {
    let output_dir = documents_output_dir()?;
    fs::create_dir_all(&output_dir)?;

    let mut server_port = SERVER_PORT
        .lock()
        .map_err(|_| io::Error::other("web UI server lock is unavailable"))?;
    let port = match *server_port {
        Some(port) => port,
        None => {
            let mut bound_listener = None;
            for p in 4242..=4250 {
                if let Ok(l) = TcpListener::bind(("127.0.0.1", p)) {
                    bound_listener = Some(l);
                    break;
                }
            }
            let listener = bound_listener.unwrap_or_else(|| {
                TcpListener::bind(("127.0.0.1", 0)).expect("failed to bind any port")
            });
            let port = listener.local_addr()?.port();
            let server_output_dir = output_dir.clone();
            thread::Builder::new()
                .name("clawie-webui".to_string())
                .spawn(move || serve(listener, server_output_dir))?;
            *server_port = Some(port);
            port
        }
    };

    let url = format!("http://127.0.0.1:{port}/");
    if env::var_os("CLAWIE_WEBUI_EMBEDDED").is_none() {
        open_browser(&url)?;
    }
    Ok((url, output_dir))
}

/// Start the Web UI in its own session so it survives the launching terminal.
#[cfg(unix)]
pub fn launch_detached() -> Result<(String, PathBuf), Box<dyn std::error::Error>> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    unsafe extern "C" { fn setsid() -> i32; }
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let handshake = env::temp_dir().join(format!("clawie-webui-{}-{nonce}.json", std::process::id()));
    let mut command = Command::new(env::current_exe()?);
    command.arg("webui").env("CLAWIE_WEBUI_DAEMON", "1")
        .env("CLAWIE_WEBUI_HANDSHAKE", &handshake)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and does not access Rust state.
    unsafe { command.pre_exec(|| if setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }); }
    let mut child = command.spawn()?;
    let started = Instant::now();
    loop {
        if let Ok(bytes) = fs::read(&handshake) {
            let _ = fs::remove_file(&handshake);
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            let url = value["url"].as_str().ok_or("Web UI did not return a URL")?.to_string();
            return Ok((url, PathBuf::from(value["output_dir"].as_str().ok_or("Web UI did not return an output directory")?)));
        }
        if let Some(status) = child.try_wait()? { return Err(format!("Web UI exited during startup: {status}").into()); }
        if started.elapsed() >= Duration::from_secs(15) { let _ = child.kill(); let _ = child.wait(); let _ = fs::remove_file(&handshake); return Err("Web UI startup timed out".into()); }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(not(unix))]
pub fn launch_detached() -> Result<(String, PathBuf), Box<dyn std::error::Error>> {
    Err("Detached Web UI is not supported on this platform".into())
}

pub fn announce_daemon(url: &str, output_dir: &Path) -> io::Result<()> {
    if let Some(path) = env::var_os("CLAWIE_WEBUI_HANDSHAKE") {
        let path = PathBuf::from(path);
        let temp = path.with_extension("tmp");
        fs::write(&temp, json!({"url": url, "output_dir": output_dir}).to_string())?;
        fs::rename(temp, path)?;
    }
    Ok(())
}

/// Keeps the Web UI process available from the macOS menu bar.
///
/// Menu actions:
/// - **Open Web UI** — re-open the local console in the default browser
/// - **Stop Web Console** — terminate this process (stops the local server)
///
/// Closing the terminal is not required while the menu-bar item is alive.
#[cfg(target_os = "macos")]
pub fn keep_alive_in_menu_bar(url: &str) {
    use std::sync::OnceLock;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, Sel};
    use objc2::{define_class, msg_send, sel, AnyThread, ClassType, DefinedClass, MainThreadOnly};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSImage, NSMenu, NSMenuItem, NSStatusBar,
    };
    use objc2_foundation::{MainThreadMarker, NSData, NSObject, NSObjectProtocol, NSSize, NSString};

    static WEBUI_URL: OnceLock<String> = OnceLock::new();
    let _ = WEBUI_URL.set(url.to_string());

    /// Target for status-bar menu item actions.
    #[derive(Debug, Default)]
    struct StatusBarIvars;

    define_class!(
        // SAFETY: NSObject has no subclassing requirements; controller has no Drop.
        #[unsafe(super = NSObject)]
        #[thread_kind = MainThreadOnly]
        #[ivars = StatusBarIvars]
        #[name = "ClawieWebUiStatusBarController"]
        struct StatusBarController;

        unsafe impl NSObjectProtocol for StatusBarController {}

        impl StatusBarController {
            /// Re-open the local Web UI in the default browser.
            #[unsafe(method(openWebUi:))]
            fn open_web_ui(&self, _sender: Option<&AnyObject>) {
                if let Some(url) = WEBUI_URL.get() {
                    let _ = Command::new("open").arg(url).spawn();
                }
            }

            /// Stop the Web Console instance (terminates this process + HTTP server).
            #[unsafe(method(stopWebConsole:))]
            fn stop_web_console(&self, _sender: Option<&AnyObject>) {
                let mtm = MainThreadMarker::from(self);
                let app = NSApplication::sharedApplication(mtm);
                app.terminate(None);
            }
        }
    );

    impl StatusBarController {
        fn new(mtm: MainThreadMarker) -> Retained<Self> {
            let this = Self::alloc(mtm).set_ivars(StatusBarIvars);
            // SAFETY: NSObject's init signature is correct.
            unsafe { msg_send![super(this), init] }
        }

        fn as_any(&self) -> &AnyObject {
            // StatusBarController is an NSObject subclass; cast to AnyObject for setTarget.
            let ptr = self as *const Self as *const AnyObject;
            // SAFETY: Self is a valid Objective-C object for the menu lifetime.
            unsafe { &*ptr }
        }
    }

    fn menu_item(
        mtm: MainThreadMarker,
        title: &str,
        action: Option<Sel>,
        key: &str,
        target: Option<&AnyObject>,
        enabled: bool,
    ) -> Retained<NSMenuItem> {
        // SAFETY: initWithTitle:action:keyEquivalent: is the standard AppKit initializer.
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                action,
                &NSString::from_str(key),
            )
        };
        if let Some(target) = target {
            // SAFETY: target is retained on the stack for the whole AppKit run loop.
            unsafe { item.setTarget(Some(target)) };
        }
        item.setEnabled(enabled);
        item
    }

    let mtm = MainThreadMarker::new().expect("the Web UI must start on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let controller = StatusBarController::new(mtm);
    let target = controller.as_any();

    let status_item = NSStatusBar::systemStatusBar().statusItemWithLength(-1.0);
    let button = status_item
        .button(mtm)
        .expect("status-bar item has a button");
    let mascot_data = NSData::with_bytes(include_bytes!("../../../../../clawie-pixel-shrimp.png"));
    if let Some(mascot) = NSImage::initWithData(NSImage::alloc(), &mascot_data) {
        mascot.setSize(NSSize::new(20.0, 16.4));
        mascot.setTemplate(true);
        button.setImage(Some(&mascot));
    }
    button.setToolTip(Some(&NSString::from_str(
        "Clawie Web Console — click for Open / Stop",
    )));

    let menu = NSMenu::new(mtm);
    menu.setTitle(&NSString::from_str("Clawie"));

    menu.addItem(&menu_item(
        mtm,
        "Clawie Web Console is running",
        None,
        "",
        None,
        false,
    ));
    menu.addItem(&NSMenuItem::separatorItem(mtm));
    menu.addItem(&menu_item(
        mtm,
        "Open Web UI",
        Some(sel!(openWebUi:)),
        "o",
        Some(target),
        true,
    ));
    menu.addItem(&menu_item(
        mtm,
        "Stop Web Console",
        Some(sel!(stopWebConsole:)),
        "q",
        Some(target),
        true,
    ));

    status_item.setMenu(Some(&menu));

    // Keep controller + status item alive for the AppKit run loop.
    let _keep = (controller, status_item);
    app.run();
}

#[cfg(not(target_os = "macos"))]
pub fn keep_alive_in_menu_bar(_url: &str) { loop { thread::park(); } }

fn documents_output_dir() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not configured"))?;
    Ok(home.join("Documents").join("Clawie WebUI"))
}

fn serve(listener: TcpListener, output_dir: PathBuf) {
    for connection in listener.incoming() {
        match connection {
            Ok(stream) => {
                let dir = output_dir.clone();
                let _ = thread::Builder::new()
                    .name("clawie-webui-conn".to_string())
                    .spawn(move || {
                        let mut stream = stream;
                        if let Err(error) = handle_connection(&mut stream, &dir) {
                            let _ = write_json_response(
                                &mut stream,
                                "500 Internal Server Error",
                                &json!({"ok": false, "error": error.to_string()}).to_string(),
                            );
                        }
                    });
            }
            Err(error) => eprintln!("webui: connection failed: {error}"),
        }
    }
}

fn handle_connection(stream: &mut TcpStream, output_dir: &Path) -> io::Result<()> {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let request = read_request(stream)?;
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP request"))?;
    let headers = String::from_utf8_lossy(&request[..header_end]);
    let request_line = headers.lines().next().unwrap_or_default();
    if !host_is_loopback(&headers) {
        return write_json_response(
            stream,
            "403 Forbidden",
            r#"{"ok":false,"error":"host not allowed"}"#,
        );
    }

    match request_line {
        line if line.starts_with("GET / ") => write_html_response(stream, WEB_UI_HTML),
        line if line.starts_with("GET /clawie-mascot.png ") => write_binary_response(
            stream,
            "200 OK",
            "image/png",
            &clawie_mascot_png(),
        ),
        line if line.starts_with("GET /manifest.webmanifest ") => write_response(
            stream,
            "200 OK",
            "application/manifest+json",
            WEB_APP_MANIFEST,
        ),
        line if line.starts_with("GET /service-worker.js ") => write_response(
            stream,
            "200 OK",
            "application/javascript; charset=utf-8",
            SERVICE_WORKER_JS,
        ),
        line if line.starts_with("GET /icon.svg ") || line.starts_with("GET /icon.svg?") => {
            write_response(stream, "200 OK", "image/svg+xml", WEB_APP_ICON_SVG)
        }
        line if line.starts_with("GET /health ") => {
            write_json_response(stream, "200 OK", r#"{"ok":true}"#)
        }
        line if line.starts_with("GET /locations ") => {
            let locations = suggested_locations(output_dir)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "locations": locations}).to_string(),
            )
        }
        line if line.starts_with("GET /instances ") => {
            let instances = running_clawie_instances()?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "instances": instances}).to_string(),
            )
        }
        line if line.starts_with("GET /instance-log?") => {
            let pid = query_value(request_line, "pid")
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing pid"))?;
            let log = instance_log(pid)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "log": log}).to_string(),
            )
        }
        line if line.starts_with("GET /ws-log?") || line.starts_with("GET /ws-log ") => {
            let mut ws_key = None;
            for header_line in headers.lines() {
                let parts: Vec<&str> = header_line.splitn(2, ':').collect();
                if parts.len() == 2 && parts[0].trim().to_ascii_lowercase() == "sec-websocket-key" {
                    ws_key = Some(parts[1].trim().to_string());
                    break;
                }
            }

            if let Some(key) = ws_key {
                let magic = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
                let mut input = key.as_bytes().to_vec();
                input.extend_from_slice(magic);
                let hash = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &input);

                use base64::Engine;
                let accept = base64::prelude::BASE64_STANDARD.encode(hash.as_ref());

                let response = format!(
                    "HTTP/1.1 101 Switching Protocols\r\n\
                     Upgrade: websocket\r\n\
                     Connection: Upgrade\r\n\
                     Sec-WebSocket-Accept: {}\r\n\r\n",
                    accept
                );
                stream.write_all(response.as_bytes())?;

                let pid = query_value(request_line, "pid")
                    .and_then(|value| value.parse::<u32>().ok())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing pid"))?;

                stream.set_nonblocking(true)?;
                let mut last_len = 0;
                loop {
                    let mut buf = [0u8; 1];
                    match stream.peek(&mut buf) {
                        Ok(0) => break,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                        Ok(_) => {
                            let _ = stream.read(&mut buf);
                        }
                    }

                    if let Ok(log) = instance_log(pid) {
                        let events = log["events"].as_array().cloned().unwrap_or_default();
                        if events.len() > last_len {
                            for event in &events[last_len..] {
                                if let Some(event_str) = event.as_str() {
                                    let frame = make_ws_text_frame(event_str);
                                    stream.set_nonblocking(false)?;
                                    if stream.write_all(&frame).is_err() {
                                        return Ok(());
                                    }
                                    stream.set_nonblocking(true)?;
                                }
                            }
                            last_len = events.len();
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
                return Ok(());
            } else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Missing Sec-WebSocket-Key header",
                ));
            }
        }
        line if line.starts_with("POST /instance-action ") => {
            let payload: InstanceActionRequest =
                parse_json_body(&request, header_end, "instance action")?;
            run_instance_action(&payload)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "pid": payload.pid, "action": payload.action}).to_string(),
            )
        }
        line if line.starts_with("POST /files ") => {
            let payload: DirectoryRequest = parse_json_body(&request, header_end, "files")?;
            let directory = resolve_output_directory(output_dir, &payload.directory)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "directory": directory.display().to_string(),
                    "files": list_code_files(&directory)?,
                })
                .to_string(),
            )
        }
        line if line.starts_with("POST /load ") => {
            let payload: LoadRequest = parse_json_body(&request, header_end, "load")?;
            let directory = resolve_output_directory(output_dir, &payload.directory)?;
            let (code, improvements) = load_workspace_files(&directory, &payload.filename)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "filename": payload.filename,
                    "code": code,
                    "improvements": improvements,
                })
                .to_string(),
            )
        }
        line if line.starts_with("POST /save ") => {
            let payload: SaveRequest = parse_json_body(&request, header_end, "save")?;
            let directory = resolve_output_directory(output_dir, &payload.directory)?;
            let saved = save_workspace_files(&directory, &payload)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "code_path": saved.0.display().to_string(),
                    "improvements_path": saved.1.display().to_string(),
                })
                .to_string(),
            )
        }
        line if line.starts_with("POST /select-directory ") => {
            let selected = select_directory_via_dialog()?;
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "directory": selected,
                })
                .to_string(),
            )
        }
        line if line.starts_with("GET /api/terminal-connection ") => {
            let connection = terminal_connection();
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "provider": connection.provider,
                    "model": connection.model,
                    "credential_source": connection.credential_source,
                    "base_url_configured": connection.base_url.is_some(),
                    "ready": connection.api_key.is_some(),
                })
                .to_string(),
            )
        }
        line if line.starts_with("POST /api/terminal-connection/test ") => {
            let connection = terminal_connection();
            let api_key = connection.api_key.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "No API key is available to the terminal for {}.",
                        connection.provider
                    ),
                )
            })?;
            match test_api_connection(&TestConnectionRequest {
                provider: connection.provider,
                api_key: api_key.to_string(),
                base_url: connection.base_url,
                model: Some(connection.model),
            }) {
                Ok(()) => write_json_response(stream, "200 OK", r#"{"ok":true}"#),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("GET /api/settings ") => {
            let config_home = runtime::default_config_home();
            let settings_path = config_home.join("settings.json");
            let content = if settings_path.exists() {
                fs::read_to_string(&settings_path).unwrap_or_else(|_| "{}".to_string())
            } else {
                "{}".to_string()
            };
            let settings = serde_json::from_str::<serde_json::Value>(&content).unwrap_or(json!({}));
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "settings": redact_settings_secrets(settings)
                }).to_string(),
            )
        }
        line if line.starts_with("POST /api/settings ") => {
            let payload: serde_json::Value =
                parse_json_body(&request, header_end, "save settings")?;
            let config_home = runtime::default_config_home();
            fs::create_dir_all(&config_home)?;
            let settings_path = config_home.join("settings.json");
            let mut current = if settings_path.exists() {
                let content = fs::read_to_string(&settings_path)?;
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&content)
                    .unwrap_or_default()
            } else {
                serde_json::Map::new()
            };
            if let Some(obj) = payload.as_object() {
                for (k, v) in obj {
                    current.insert(k.clone(), v.clone());
                }
            }
            fs::write(
                &settings_path,
                serde_json::to_string_pretty(&serde_json::Value::Object(current))?,
            )?;
            restrict_settings_file_permissions(&config_home, &settings_path);
            write_json_response(stream, "200 OK", r#"{"ok":true}"#)
        }
        line if line.starts_with("POST /test-connection ") => {
            let mut payload: TestConnectionRequest =
                parse_json_body(&request, header_end, "test connection")?;
            let provider = normalize_provider(&payload.provider);
            if clean_api_key(Some(&payload.api_key)).is_none()
                && matches!(provider.as_str(), "openrouter" | "nous")
            {
                let settings = read_webui_settings();
                let key_name = if provider == "openrouter" {
                    "OPENROUTER_API_KEY"
                } else {
                    "NOUS_API_KEY"
                };
                if let Some(saved_key) = setting_string(&settings, key_name) {
                    payload.api_key = saved_key;
                }
            }
            match test_api_connection(&payload) {
                Ok(_) => write_json_response(stream, "200 OK", r#"{"ok":true}"#),
                Err(e) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": e.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/provider-models ") => {
            let payload: ProviderModelsRequest =
                parse_json_body(&request, header_end, "provider models")?;
            match discover_provider_models(&payload) {
                Ok(models) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "provider": normalize_provider(&payload.provider), "models": models}).to_string(),
                ),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/developer-connections/status ") => {
            let payload: DeveloperConnectionRequest =
                parse_json_body(&request, header_end, "developer connection status")?;
            match developer_connection_status(output_dir, &payload.directory) {
                Ok(status) => write_json_response(stream, "200 OK", &status.to_string()),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/developer-connections/github/connect ") => {
            let payload: DeveloperConnectionRequest =
                parse_json_body(&request, header_end, "GitHub connection")?;
            let result = integration_workspace(output_dir, &payload.directory)
                .and_then(|directory| launch_developer_login("github", &directory));
            match result {
                Ok(message) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "message": message}).to_string(),
                ),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/developer-connections/github/push ") => {
            let payload: DeveloperConnectionRequest =
                parse_json_body(&request, header_end, "GitHub push")?;
            let result = integration_workspace(output_dir, &payload.directory)
                .and_then(|directory| push_workspace_to_github(&directory));
            match result {
                Ok(output) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "output": output}).to_string(),
                ),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/developer-connections/vercel/connect ") => {
            let payload: DeveloperConnectionRequest =
                parse_json_body(&request, header_end, "Vercel connection")?;
            let result = integration_workspace(output_dir, &payload.directory)
                .and_then(|directory| launch_developer_login("vercel", &directory));
            match result {
                Ok(message) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "message": message}).to_string(),
                ),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /api/developer-connections/vercel/deploy ") => {
            let payload: DeveloperConnectionRequest =
                parse_json_body(&request, header_end, "Vercel deploy")?;
            let result = integration_workspace(output_dir, &payload.directory).and_then(|directory| {
                deploy_workspace_to_vercel(&directory, payload.production)
            });
            match result {
                Ok(output) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": true, "output": output, "production": payload.production}).to_string(),
                ),
                Err(error) => write_json_response(
                    stream,
                    "200 OK",
                    &json!({"ok": false, "error": error.to_string()}).to_string(),
                ),
            }
        }
        line if line.starts_with("POST /chat ") => {
            let payload: ChatRequest = parse_json_body(&request, header_end, "chat")?;
            let session_id = web_session_id(payload.session_id.as_deref());
            if payload.message.trim() == "/compact" {
                let (removed, kept) = compact_web_session(&session_id)?;
                let reply = if removed == 0 {
                    "This session is already compact enough. You can continue here.".to_string()
                } else {
                    format!(
                        "Compacted {removed} older messages into a session summary. Kept {kept} recent messages and continued in this same session."
                    )
                };
                write_json_response(
                    stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "reply": reply,
                        "session_id": session_id,
                        "compacted": true,
                        "suggest_compact": false,
                        "input_tokens": 0,
                        "output_tokens": 0,
                        "estimated_cost": "$0.00",
                    })
                    .to_string(),
                )
            } else {
                let prompt = prepare_web_chat_prompt(&session_id, &payload.message)?;
                let response_data = run_clawie_prompt(
                    &prompt,
                    payload.provider.as_deref(),
                    payload.model.as_deref(),
                    payload.openai_api_key.as_deref(),
                    payload.anthropic_api_key.as_deref(),
                    payload.gemini_api_key.as_deref(),
                    payload.xai_api_key.as_deref(),
                    payload.kimi_api_key.as_deref(),
                    payload.openrouter_api_key.as_deref(),
                    payload.nous_api_key.as_deref(),
                    payload.openai_base_url.as_deref(),
                    payload.gemini_base_url.as_deref(),
                    payload.xai_base_url.as_deref(),
                    payload.kimi_base_url.as_deref(),
                    payload.lean_mode.as_deref(),
                    payload.max_turns,
                    payload.token_budget,
                )?;
                let assistant_record = response_data["clarification"]["question"]
                    .as_str()
                    .or_else(|| response_data["reply"].as_str())
                    .unwrap_or_default();
                let context_tokens =
                    record_web_chat_turn(&session_id, &payload.message, assistant_record)?;
                let context_window = web_context_budget(payload.model.as_deref());
                let suggest_compact = context_tokens >= context_window.saturating_mul(80) / 100;
                write_json_response(
                    stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "reply": response_data["reply"],
                        "clarification": response_data["clarification"],
                        "test_offer": response_data["test_offer"],
                        "session_id": session_id,
                        "context_tokens": context_tokens,
                        "context_window": context_window,
                        "suggest_compact": suggest_compact,
                        "compacted": false,
                        "input_tokens": response_data["input_tokens"],
                        "output_tokens": response_data["output_tokens"],
                        "estimated_cost": response_data["estimated_cost"],
                    })
                    .to_string(),
                )
            }
        }
        line if line.starts_with("POST /upload ") => {
            let payload: UploadRequest = parse_json_body(&request, header_end, "upload")?;
            let directory = resolve_output_directory(output_dir, &payload.directory)?;
            let file_path = directory.join(safe_relative_path(&payload.filename)?);
            if let Some(parent) = file_path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&file_path, &payload.content)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "filename": payload.filename,
                    "path": file_path.display().to_string(),
                })
                .to_string(),
            )
        }
        // ── Automations API (Phase A: persist + run once + history) ──────────
        line if line.starts_with("GET /automations ")
            || line.starts_with("GET /automations?") =>
        {
            let workflows = list_automations()?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "workflows": workflows}).to_string(),
            )
        }
        line if line.starts_with("GET /automations/get?") => {
            let id = query_value(request_line, "id").ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "missing automation id")
            })?;
            let workflow = load_automation(&id)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "workflow": workflow}).to_string(),
            )
        }
        line if line.starts_with("POST /automations/save ") => {
            let payload: AutomationSaveRequest =
                parse_json_body(&request, header_end, "automation save")?;
            let saved = save_automation(
                payload.id.as_deref(),
                payload.name.as_deref(),
                payload.workflow,
            )?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "workflow": saved}).to_string(),
            )
        }
        line if line.starts_with("POST /automations/delete ") => {
            let payload: AutomationDeleteRequest =
                parse_json_body(&request, header_end, "automation delete")?;
            delete_automation(&payload.id)?;
            write_json_response(stream, "200 OK", r#"{"ok":true}"#)
        }
        line if line.starts_with("GET /automations/runs") => {
            let workflow_id = query_value(request_line, "workflow_id");
            let runs = list_automation_runs(workflow_id.as_deref())?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "runs": runs}).to_string(),
            )
        }
        line if line.starts_with("POST /automations/run ") => {
            let payload: AutomationRunRequest =
                parse_json_body(&request, header_end, "automation run")?;
            let run = run_automation_once(&payload)?;
            write_json_response(
                stream,
                "200 OK",
                &json!({"ok": true, "run": run}).to_string(),
            )
        }
        _ => write_json_response(
            stream,
            "404 Not Found",
            r#"{"ok":false,"error":"not found"}"#,
        ),
    }
}

fn make_ws_text_frame(text: &str) -> Vec<u8> {
    let payload = text.as_bytes();
    let len = payload.len();
    let mut frame = Vec::new();
    frame.push(0x81); // FIN + Text opcode
    if len <= 125 {
        frame.push(len as u8);
    } else if len <= 65535 {
        frame.push(126);
        frame.push((len >> 8) as u8);
        frame.push((len & 0xff) as u8);
    } else {
        frame.push(127);
        for i in (0..8).rev() {
            frame.push((len >> (i * 8)) as u8);
        }
    }
    frame.extend_from_slice(payload);
    frame
}

fn select_directory_via_dialog() -> io::Result<Option<String>> {
    if cfg!(target_os = "macos") {
        let run_result = Command::new("osascript")
            .arg("-e")
            .arg("POSIX path of (choose folder with prompt \"Select Clawie Workspace Folder\")")
            .output();
        match run_result {
            Ok(output) => {
                if output.status.success() {
                    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    if !path.is_empty() {
                        return Ok(Some(path));
                    }
                }
            }
            Err(e) => {
                eprintln!("webui: failed to spawn osascript: {e}");
            }
        }
    }
    Ok(None)
}

fn running_clawie_instances() -> io::Result<Vec<serde_json::Value>> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,stat=,etime=,command="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("failed to list running processes"));
    }

    let current_pid = std::process::id();
    let processes = String::from_utf8_lossy(&output.stdout);
    let rows = processes
        .lines()
        .filter_map(parse_process_line)
        .collect::<Vec<_>>();
    let candidate_pids = rows
        .iter()
        .filter(|process| is_clawie_instance_candidate(process, current_pid))
        .map(|process| process.pid)
        .collect::<std::collections::HashSet<_>>();
    let mut instances = rows
        .iter()
        .filter(|process| candidate_pids.contains(&process.pid))
        .filter(|process| !candidate_pids.contains(&process.ppid))
        .map(clawie_process_to_json)
        .collect::<Vec<_>>();

    instances.sort_by_key(|instance| {
        instance
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default()
    });
    Ok(instances)
}

#[derive(Debug, Clone)]
struct ProcessInfo {
    pid: u32,
    ppid: u32,
    stat: String,
    elapsed: String,
    command: String,
}

fn parse_process_line(line: &str) -> Option<ProcessInfo> {
    let mut parts = line.split_whitespace();
    let pid = parts.next()?.parse::<u32>().ok()?;
    let ppid = parts.next()?.parse::<u32>().ok()?;
    let stat = parts.next()?.to_string();
    let elapsed = parts.next()?.to_string();
    let command = parts.collect::<Vec<_>>().join(" ");
    Some(ProcessInfo {
        pid,
        ppid,
        stat,
        elapsed,
        command,
    })
}

fn is_clawie_instance_candidate(process: &ProcessInfo, current_pid: u32) -> bool {
    let command_lower = process.command.to_ascii_lowercase();

    if command_lower.contains("ps -axo")
        || command_lower.contains("node --check")
        || command_lower.contains("rg -n")
        || command_lower.contains("rustc ")
        || process.pid == current_pid
        || command_lower.contains(" webui")
        || command_lower.contains(" web-ui")
    {
        return false;
    }

    command_lower.contains("target/debug/claw")
        || command_lower.contains("target/release/claw")
        || command_lower.contains("rusty-claude-cli")
        || command_lower.contains("cargo run")
        || command_lower.contains("/claw ")
        || command_lower.contains("./clawie")
        || command_lower.ends_with("/clawie")
        || command_lower.starts_with("claw ")
}

fn clawie_process_to_json(process: &ProcessInfo) -> serde_json::Value {
    let command = process.command.clone();
    let command_lower = command.to_ascii_lowercase();

    let kind = if command_lower.contains("target/debug/claw")
        || command_lower.contains("target/release/claw")
        || command_lower.contains("/claw ")
    {
        "Clawie CLI"
    } else if command_lower.contains("cargo run") {
        "Clawie Cargo"
    } else if command_lower.contains("./clawie") || command_lower.ends_with("/clawie") {
        "Clawie Launcher"
    } else {
        "Clawie"
    };
    let active = process.stat.contains('R') || command_lower.contains(" prompt ");
    let display_command = if command.chars().count() > 180 {
        format!("{}...", command.chars().take(180).collect::<String>())
    } else {
        command
    };

    json!({
        "pid": process.pid,
        "ppid": process.ppid,
        "stat": process.stat,
        "elapsed": process.elapsed,
        "elapsed_seconds": parse_elapsed_seconds(&process.elapsed),
        "kind": kind,
        "current": false,
        "active": active,
        "command": display_command,
    })
}

fn parse_elapsed_seconds(value: &str) -> u64 {
    let mut day_split = value.split('-');
    let first = day_split.next().unwrap_or_default();
    let (days, time_part) = if let Some(rest) = day_split.next() {
        (first.parse::<u64>().unwrap_or_default(), rest)
    } else {
        (0, first)
    };
    let parts = time_part
        .split(':')
        .filter_map(|part| part.parse::<u64>().ok())
        .collect::<Vec<_>>();
    let time_seconds = match parts.as_slice() {
        [hours, minutes, seconds] => hours * 3600 + minutes * 60 + seconds,
        [minutes, seconds] => minutes * 60 + seconds,
        [seconds] => *seconds,
        _ => 0,
    };
    days * 86_400 + time_seconds
}

fn query_value(request_line: &str, key: &str) -> Option<String> {
    let path = request_line.split_whitespace().nth(1)?;
    let query = path.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| value.to_string())
    })
}

fn require_known_clawie_instance(pid: u32) -> io::Result<()> {
    let instances = running_clawie_instances()?;
    let is_known_instance = instances.iter().any(|instance| {
        instance.get("pid").and_then(serde_json::Value::as_u64) == Some(u64::from(pid))
    });
    if is_known_instance {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("pid {pid} is not a running Clawie CLI instance"),
        ))
    }
}

fn instance_log(pid: u32) -> io::Result<serde_json::Value> {
    if pid != std::process::id() {
        require_known_clawie_instance(pid)?;
    }
    let output = Command::new("ps")
        .args([
            "-p",
            &pid.to_string(),
            "-o",
            "pid=,ppid=,stat=,etime=,lstart=,command=",
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("process {pid} is not running"),
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().next().unwrap_or_default().trim();
    if line.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("process {pid} is not running"),
        ));
    }

    let mut parts = line.split_whitespace();
    let parsed_pid = parts.next().unwrap_or_default();
    let ppid = parts.next().unwrap_or_default();
    let stat = parts.next().unwrap_or_default();
    let elapsed = parts.next().unwrap_or_default();
    let started = (0..5)
        .filter_map(|_| parts.next())
        .collect::<Vec<_>>()
        .join(" ");
    let command = parts.collect::<Vec<_>>().join(" ");
    let events = vec![
        format!("Detected process PID {parsed_pid}."),
        format!("Parent process PID {ppid}."),
        format!("State {stat}, elapsed {elapsed}."),
        format!("Started {started}."),
        format!("Command: {command}"),
    ];

    Ok(json!({
        "pid": parsed_pid,
        "ppid": ppid,
        "stat": stat,
        "elapsed": elapsed,
        "started": started,
        "command": command,
        "events": events,
    }))
}

fn run_instance_action(payload: &InstanceActionRequest) -> io::Result<()> {
    if payload.action != "terminate" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unsupported instance action: {}", payload.action),
        ));
    }
    require_known_clawie_instance(payload.pid)?;

    let output = Command::new("kill")
        .args(["-TERM", &payload.pid.to_string()])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(io::Error::other(if stderr.is_empty() {
            format!("failed to terminate pid {}", payload.pid)
        } else {
            stderr
        }))
    }
}

fn parse_json_body<T>(request: &[u8], header_end: usize, name: &str) -> io::Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_slice(&request[header_end + 4..]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid {name} request: {error}"),
        )
    })
}

fn suggested_locations(default_output_dir: &Path) -> io::Result<Vec<serde_json::Value>> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not configured"))?;
    let cwd = env::current_dir()?;
    Ok([
        ("Clawie WebUI", default_output_dir.to_path_buf()),
        ("Documents", home.join("Documents")),
        ("Desktop", home.join("Desktop")),
        ("Downloads", home.join("Downloads")),
        ("Current project", cwd),
    ]
    .into_iter()
    .map(|(label, path)| json!({"label": label, "path": path.display().to_string()}))
    .collect())
}

fn resolve_output_directory(default_output_dir: &Path, requested: &str) -> io::Result<PathBuf> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Ok(default_output_dir.to_path_buf());
    }
    let expanded = if requested == "~" || requested.starts_with("~/") {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not configured"))?;
        if requested == "~" {
            home
        } else {
            home.join(&requested[2..])
        }
    } else {
        PathBuf::from(requested)
    };
    if !expanded.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "save location must be an absolute folder path",
        ));
    }
    Ok(expanded)
}

const SKIP_LIST_DIR_NAMES: &[&str] = &[
    "target",
    "node_modules",
    "__pycache__",
    ".git",
    "dist",
    "build",
    ".venv",
    "venv",
];
const MAX_LISTED_FILES: usize = 400;

fn list_code_files(output_dir: &Path) -> io::Result<Vec<String>> {
    if !output_dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    collect_code_files(output_dir, output_dir, &mut files)?;
    files.sort_by_key(|name| name.to_ascii_lowercase());
    Ok(files)
}

fn collect_code_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> io::Result<()> {
    if files.len() >= MAX_LISTED_FILES {
        return Ok(());
    }
    let mut entries = fs::read_dir(dir)?.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if files.len() >= MAX_LISTED_FILES {
            break;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            if SKIP_LIST_DIR_NAMES.contains(&name) {
                continue;
            }
            collect_code_files(root, &path, files)?;
            continue;
        }
        if !path.is_file() || name.ends_with(".improvements.md") {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(&path);
        if let Some(rel) = rel.to_str() {
            files.push(rel.replace('\\', "/"));
        }
    }
    Ok(())
}

fn load_workspace_files(
    output_dir: &Path,
    requested_filename: &str,
) -> io::Result<(String, String)> {
    let filename = safe_relative_path(requested_filename)?;
    let code_path = output_dir.join(&filename);
    let stem = filename
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("code");
    let improvements_path = match filename.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            output_dir.join(parent).join(format!("{stem}.improvements.md"))
        }
        _ => output_dir.join(format!("{stem}.improvements.md")),
    };
    let code = fs::read_to_string(code_path)?;
    let improvements = fs::read_to_string(improvements_path)
        .unwrap_or_default()
        .lines()
        .skip_while(|line| line.starts_with('#') || line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Ok((code, improvements))
}

fn read_request(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = [0_u8; 8192];
    let mut expected_len = None;

    loop {
        let count = stream.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..count]);
        if request.len() > MAX_REQUEST_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request is larger than 5 MB",
            ));
        }

        if expected_len.is_none() {
            if let Some(header_end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let content_length = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                });
                expected_len = Some(header_end + 4 + content_length.unwrap_or(0));
            }
        }

        if expected_len.is_some_and(|length| request.len() >= length) {
            request.truncate(expected_len.unwrap_or(request.len()));
            break;
        }
    }

    Ok(request)
}

fn save_workspace_files(
    output_dir: &Path,
    payload: &SaveRequest,
) -> io::Result<(PathBuf, PathBuf)> {
    let filename = safe_relative_path(&payload.filename)?;
    let code_path = output_dir.join(&filename);
    if let Some(parent) = code_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let stem = filename
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("code");
    let improvements_path = match filename.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            output_dir.join(parent).join(format!("{stem}.improvements.md"))
        }
        _ => output_dir.join(format!("{stem}.improvements.md")),
    };

    fs::write(&code_path, &payload.code)?;
    fs::write(
        &improvements_path,
        format!(
            "# Improvements for `{}`\n\n{}\n",
            filename.display(),
            payload.improvements.trim()
        ),
    )?;
    Ok((code_path, improvements_path))
}

fn safe_filename(input: &str) -> io::Result<String> {
    let filename = input.trim();
    let path = Path::new(filename);
    let is_single_normal_component = path.components().count() == 1
        && path.file_name().and_then(|value| value.to_str()) == Some(filename)
        && filename != "."
        && filename != ".."
        && !filename.contains(['/', '\\', '\0']);
    if !is_single_normal_component {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filename must be a single file name without folders",
        ));
    }
    Ok(filename.to_string())
}

fn safe_relative_path(input: &str) -> io::Result<PathBuf> {
    let trimmed = input.trim().replace('\\', "/");
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "upload path cannot be empty",
        ));
    }
    let path = Path::new(&trimmed);
    if path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "upload path must be relative",
        ));
    }

    let mut safe = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => {
                let part = part.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "upload path must be utf-8")
                })?;
                if part.is_empty() || part == "." || part == ".." {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "upload path contains an invalid segment",
                    ));
                }
                safe.push(part);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "upload path contains an invalid segment",
                ));
            }
        }
    }

    if safe.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "upload path must include a file name",
        ));
    }
    Ok(safe)
}

struct TerminalConnection {
    provider: String,
    model: String,
    api_key: Option<String>,
    base_url: Option<String>,
    credential_source: &'static str,
}

fn terminal_connection() -> TerminalConnection {
    let settings = read_webui_settings();
    let provider = setting_string(&settings, "provider")
        .or_else(|| env_value("CLAWIE_PROVIDER"))
        .or_else(|| setting_string(&settings, "preferredProvider"))
        .unwrap_or_else(|| "openai".to_string());
    let provider = normalize_provider(&provider);
    let model = setting_string(&settings, "model")
        .or_else(|| env_value("CLAWIE_MODEL"))
        .unwrap_or_else(|| default_model_for_provider(&provider).to_string());
    let (key_names, url_names): (&[&str], &[&str]) = match provider.as_str() {
        "anthropic" => (&["ANTHROPIC_API_KEY"], &["ANTHROPIC_BASE_URL"]),
        "gemini" => (&["GEMINI_API_KEY", "GOOGLE_API_KEY"], &["GEMINI_BASE_URL"]),
        "xai" => (&["XAI_API_KEY"], &["XAI_BASE_URL"]),
        "kimi" => (
            &["MOONSHOT_API_KEY", "KIMI_API_KEY"],
            &["MOONSHOT_BASE_URL"],
        ),
        "openrouter" => (&["OPENROUTER_API_KEY"], &["OPENROUTER_BASE_URL"]),
        "nous" => (&["NOUS_API_KEY"], &["NOUS_BASE_URL"]),
        _ => (&["OPENAI_API_KEY"], &["OPENAI_BASE_URL"]),
    };
    let terminal_key = first_env_value(key_names);
    let api_key = terminal_key
        .clone()
        .or_else(|| first_setting_value(&settings, key_names));
    let base_url = first_env_value(url_names)
        .or_else(|| first_setting_value(&settings, url_names))
        .or_else(|| provider_default_base_url(&provider).map(str::to_string));
    let credential_source = if terminal_key.is_some() {
        "terminal environment"
    } else if api_key.is_some() {
        "Clawie settings"
    } else {
        "not configured"
    };

    TerminalConnection {
        provider,
        model,
        api_key,
        base_url,
        credential_source,
    }
}

fn read_webui_settings() -> serde_json::Value {
    let path = runtime::default_config_home().join("settings.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_else(|| json!({}))
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn setting_string(settings: &serde_json::Value, name: &str) -> Option<String> {
    settings
        .get(name)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn first_env_value(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| env_value(name))
}

fn first_setting_value(settings: &serde_json::Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| setting_string(settings, name))
}

fn normalize_provider(provider: &str) -> String {
    match provider.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => "anthropic",
        "gemini" | "google" => "gemini",
        "xai" | "grok" => "xai",
        "kimi" | "moonshot" => "kimi",
        "openrouter" | "open-router" => "openrouter",
        "nous" | "nous research" | "nous-research" | "nousresearch" => "nous",
        _ => "openai",
    }
    .to_string()
}

fn default_model_for_provider(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "claude-3-5-sonnet",
        "gemini" => "gemini-1.5-pro",
        "xai" => "grok-3",
        "kimi" => "moonshot-v1-auto",
        "openrouter" => "openrouter/auto",
        "nous" => "openrouter/auto",
        _ => "gpt-4.1",
    }
}

fn provider_default_base_url(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "nous" => Some("https://inference-api.nousresearch.com/v1"),
        _ => None,
    }
}

fn test_api_connection(req: &TestConnectionRequest) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;

    if req.provider == "anthropic" {
        let url = req
            .base_url
            .as_deref()
            .unwrap_or("https://api.anthropic.com")
            .trim_end_matches('/');
        let url = format!("{}/v1/messages", url);
        let model = req.model.as_deref().unwrap_or("claude-3-5-sonnet-20240620");

        let response = client
            .post(&url)
            .header("x-api-key", &req.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&json!({
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = response
                .text()
                .unwrap_or_else(|_| "Unknown error".to_string());
            let err_msg = if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                parsed["error"]["message"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or(text)
            } else {
                text
            };
            Err(format!(
                "Anthropic API returned status {}: {}",
                status.as_u16(),
                err_msg
            )
            .into())
        }
    } else if matches!(req.provider.as_str(), "openai" | "openrouter" | "nous") {
        let default_url = provider_default_base_url(&req.provider)
            .unwrap_or("https://api.openai.com/v1");
        let url = req
            .base_url
            .as_deref()
            .unwrap_or(default_url)
            .trim_end_matches('/');
        let url = format!("{}/chat/completions", url);
        let model = req
            .model
            .as_deref()
            .unwrap_or_else(|| default_model_for_provider(&req.provider));

        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", req.api_key))
            .header("content-type", "application/json")
            .json(&json!({
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = response
                .text()
                .unwrap_or_else(|_| "Unknown error".to_string());
            let err_msg = if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                parsed["error"]["message"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or(text)
            } else {
                text
            };
            Err(format!(
                "{} API returned status {}: {}",
                req.provider,
                status.as_u16(),
                err_msg
            )
            .into())
        }
    } else if req.provider == "gemini" {
        let url = req
            .base_url
            .as_deref()
            .unwrap_or("https://generativelanguage.googleapis.com/v1beta/openai")
            .trim_end_matches('/');
        let url = format!("{}/chat/completions", url);
        let model = req.model.as_deref().unwrap_or("gemini-1.5-pro");

        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", req.api_key))
            .header("content-type", "application/json")
            .json(&json!({
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = response
                .text()
                .unwrap_or_else(|_| "Unknown error".to_string());
            let err_msg = if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                parsed["error"]["message"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or(text)
            } else {
                text
            };
            Err(format!(
                "Gemini API returned status {}: {}",
                status.as_u16(),
                err_msg
            )
            .into())
        }
    } else if req.provider == "xai" || req.provider == "kimi" {
        let default_url = if req.provider == "xai" {
            "https://api.x.ai/v1"
        } else {
            "https://api.moonshot.cn/v1"
        };
        let url = req
            .base_url
            .as_deref()
            .unwrap_or(default_url)
            .trim_end_matches('/');
        let url = format!("{}/chat/completions", url);
        let default_model = if req.provider == "xai" {
            "grok-3"
        } else {
            "moonshot-v1-auto"
        };
        let model = req.model.as_deref().unwrap_or(default_model);

        let response = client
            .post(&url)
            .header("Authorization", format!("Bearer {}", req.api_key))
            .header("content-type", "application/json")
            .json(&json!({
                "model": model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}]
            }))
            .send()?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = response
                .text()
                .unwrap_or_else(|_| "Unknown error".to_string());
            let err_msg = if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) {
                parsed["error"]["message"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or(text)
            } else {
                text
            };
            Err(format!(
                "{} API returned status {}: {}",
                req.provider,
                status.as_u16(),
                err_msg
            )
            .into())
        }
    } else {
        Err("Unsupported provider".into())
    }
}

fn discover_provider_models(
    req: &ProviderModelsRequest,
) -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
    let provider = normalize_provider(&req.provider);
    if !matches!(provider.as_str(), "openrouter" | "nous") {
        return Err("Live model discovery is currently available for OpenRouter and Nous Research.".into());
    }

    let settings = read_webui_settings();
    let key_name = if provider == "openrouter" {
        "OPENROUTER_API_KEY"
    } else {
        "NOUS_API_KEY"
    };
    let api_key = clean_api_key(req.api_key.as_deref())
        .map(str::to_string)
        .or_else(|| env_value(key_name))
        .or_else(|| setting_string(&settings, key_name))
        .ok_or_else(|| {
            let article = if provider == "openrouter" { "an" } else { "a" };
            format!("Add {article} {provider} API key before loading models.")
        })?;
    let base_url = provider_default_base_url(&provider).expect("supported provider has base URL");
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let response = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?
        .get(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Accept", "application/json")
        .header("User-Agent", "Clawie/1.0")
        .send()?;
    let status = response.status();
    let payload: serde_json::Value = response.json()?;
    if !status.is_success() {
        let message = payload
            .pointer("/error/message")
            .or_else(|| payload.get("detail"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("The provider rejected the model catalog request.");
        return Err(format!("{} returned status {}: {message}", provider, status.as_u16()).into());
    }

    let source = payload
        .get("data")
        .and_then(serde_json::Value::as_array)
        .or_else(|| payload.as_array())
        .ok_or("The provider returned an unsupported model catalog response.")?;
    let mut models = source
        .iter()
        .filter_map(|entry| {
            let id = entry.get("id")?.as_str()?.trim();
            if id.is_empty() {
                return None;
            }
            let name = entry
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(id);
            Some(json!({
                "id": id,
                "name": name,
                "context_length": entry.get("context_length").and_then(serde_json::Value::as_u64)
            }))
        })
        .collect::<Vec<_>>();
    models.sort_by(|left, right| {
        let left = left.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
        let right = right.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
        left.to_ascii_lowercase().cmp(&right.to_ascii_lowercase())
    });
    Ok(models)
}

fn run_clawie_prompt(
    message: &str,
    provider: Option<&str>,
    model: Option<&str>,
    openai_api_key: Option<&str>,
    anthropic_api_key: Option<&str>,
    gemini_api_key: Option<&str>,
    xai_api_key: Option<&str>,
    kimi_api_key: Option<&str>,
    openrouter_api_key: Option<&str>,
    nous_api_key: Option<&str>,
    openai_base_url: Option<&str>,
    gemini_base_url: Option<&str>,
    xai_base_url: Option<&str>,
    kimi_base_url: Option<&str>,
    lean_mode: Option<&str>,
    max_turns: Option<u32>,
    token_budget: Option<u32>,
) -> io::Result<serde_json::Value> {
    let prompt = message.trim();
    if prompt.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "message cannot be empty",
        ));
    }

    let mut cmd = Command::new(env::current_exe()?);
    if let Some(m) = model {
        if !m.trim().is_empty() {
            cmd.arg("--model").arg(m);
        }
    }
    if let Some(key) = clean_api_key(openai_api_key) {
        cmd.env("OPENAI_API_KEY", key);
    } else if inherited_api_key_is_placeholder("OPENAI_API_KEY") {
        cmd.env_remove("OPENAI_API_KEY");
    }
    if let Some(key) = clean_api_key(anthropic_api_key) {
        cmd.env("ANTHROPIC_API_KEY", key);
    } else if inherited_api_key_is_placeholder("ANTHROPIC_API_KEY") {
        cmd.env_remove("ANTHROPIC_API_KEY");
    }
    if let Some(key) = clean_api_key(gemini_api_key) {
        cmd.env("GEMINI_API_KEY", key);
    } else if inherited_api_key_is_placeholder("GEMINI_API_KEY") {
        cmd.env_remove("GEMINI_API_KEY");
    }
    if let Some(key) = clean_api_key(xai_api_key) {
        cmd.env("XAI_API_KEY", key);
    } else if inherited_api_key_is_placeholder("XAI_API_KEY") {
        cmd.env_remove("XAI_API_KEY");
    }
    if let Some(key) = clean_api_key(kimi_api_key) {
        cmd.env("MOONSHOT_API_KEY", key);
    } else if inherited_api_key_is_placeholder("MOONSHOT_API_KEY") {
        cmd.env_remove("MOONSHOT_API_KEY");
    }
    if let Some(url) = openai_base_url {
        if !url.trim().is_empty() {
            cmd.env("OPENAI_BASE_URL", url.trim());
        }
    }
    if let Some(url) = gemini_base_url {
        if !url.trim().is_empty() {
            cmd.env("GEMINI_BASE_URL", url.trim());
        }
    }
    if let Some(url) = xai_base_url {
        if !url.trim().is_empty() {
            cmd.env("XAI_BASE_URL", url.trim());
        }
    }
    if let Some(url) = kimi_base_url {
        if !url.trim().is_empty() {
            cmd.env("MOONSHOT_BASE_URL", url.trim());
        }
    }
    let selected_provider = normalize_provider(provider.unwrap_or("openai"));
    if matches!(selected_provider.as_str(), "openrouter" | "nous") {
        let settings = read_webui_settings();
        let (submitted_key, key_name) = if selected_provider == "openrouter" {
            (openrouter_api_key, "OPENROUTER_API_KEY")
        } else {
            (nous_api_key, "NOUS_API_KEY")
        };
        let provider_key = clean_api_key(submitted_key)
            .map(str::to_string)
            .or_else(|| env_value(key_name))
            .or_else(|| setting_string(&settings, key_name));
        if let Some(key) = provider_key {
            cmd.env("OPENAI_API_KEY", key);
        }
        if let Some(base_url) = provider_default_base_url(&selected_provider) {
            cmd.env("OPENAI_BASE_URL", base_url);
        }
        cmd.env("CLAW_PROVIDER", "openai");
    }
    if let Some(lm) = lean_mode {
        if !lm.trim().is_empty() {
            cmd.env("CLAWIE_LEAN_MODE", lm);
        }
    }
    if let Some(mt) = max_turns {
        cmd.env("CLAWIE_MAX_TURNS", mt.to_string());
    }
    if let Some(tb) = token_budget {
        cmd.env("CLAWIE_MAX_BUDGET_TOKENS", tb.to_string());
    }
    cmd.env("CLAWIE_CLARIFICATION_MODE", "web");
    let output = cmd
        .arg("--output-format")
        .arg("json")
        .arg("prompt")
        .arg(prompt)
        .output()?;

    if output.status.success() {
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        let parsed: serde_json::Value = serde_json::from_str(&stdout_str).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse json response: {e}"),
            )
        })?;
        let reply = parsed["message"].as_str().unwrap_or("").trim().to_string();
        let input_tokens = parsed["usage"]["input_tokens"].as_u64().unwrap_or(0);
        let output_tokens = parsed["usage"]["output_tokens"].as_u64().unwrap_or(0);
        let estimated_cost = parsed["estimated_cost"]
            .as_str()
            .unwrap_or("$0.00")
            .to_string();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let clarification = stderr
            .lines()
            .find_map(|line| {
                line.strip_prefix("CLAWIE_CLARIFICATION:")
                    .and_then(|payload| serde_json::from_str::<serde_json::Value>(payload).ok())
            })
            .map(|mut value| {
                if let Some(object) = value.as_object_mut() {
                    object.insert("original_message".to_string(), json!(prompt));
                }
                value
            });
        let test_offer = response_includes_modification(&parsed) && clarification.is_none();

        return Ok(json!({
            "reply": if reply.is_empty() { "Clawie finished without text output.".to_string() } else { reply },
            "clarification": clarification,
            "test_offer": test_offer,
            "input_tokens": input_tokens,
            "output_tokens": output_tokens,
            "estimated_cost": estimated_cost,
        }));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(io::Error::other(if stderr.is_empty() {
        format!("Clawie prompt failed with status {}", output.status)
    } else {
        stderr
    }))
}

fn response_includes_modification(parsed: &serde_json::Value) -> bool {
    parsed["tool_uses"].as_array().is_some_and(|tool_uses| {
        tool_uses.iter().any(|tool| {
            tool.get("name")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|name| {
                    matches!(
                        name,
                        "write_file"
                            | "edit_file"
                            | "apply_edit"
                            | "Write"
                            | "Edit"
                            | "NotebookEdit"
                    )
                })
        })
    })
}

// ── Automations persistence + run-once executor ─────────────────────────────

fn automations_root() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(PathBuf::from))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    let root = env::var_os("CLAW_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claw"))
        .join("automations");
    fs::create_dir_all(root.join("workflows"))?;
    fs::create_dir_all(root.join("runs"))?;
    Ok(root)
}

fn safe_automation_id(id: &str) -> io::Result<String> {
    let id = id.trim();
    if id.is_empty()
        || id.len() > 80
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid automation id",
        ));
    }
    Ok(id.to_string())
}

fn new_automation_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("wf_{nanos}")
}

fn now_rfc3339() -> String {
    // Keep dependency-free: unix seconds is enough for UI sorting/display.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

fn list_automations() -> io::Result<Vec<serde_json::Value>> {
    let dir = automations_root()?.join("workflows");
    let mut items = Vec::new();
    if !dir.exists() {
        return Ok(items);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
            items.push(json!({
                "id": value.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                "name": value.get("name").and_then(|v| v.as_str()).unwrap_or("Untitled"),
                "updated_at": value.get("updated_at").cloned().unwrap_or(json!("")),
                "trigger": value.get("trigger").cloned().unwrap_or(json!({})),
                "action_count": value.get("actions").and_then(|a| a.as_array()).map(|a| a.len()).unwrap_or(0),
            }));
        }
    }
    items.sort_by(|a, b| {
        let ab = b.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
        let aa = a.get("updated_at").and_then(|v| v.as_str()).unwrap_or("");
        ab.cmp(aa)
    });
    Ok(items)
}

fn load_automation(id: &str) -> io::Result<serde_json::Value> {
    let id = safe_automation_id(id)?;
    let path = automations_root()?.join("workflows").join(format!("{id}.json"));
    let content = fs::read_to_string(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            io::Error::new(io::ErrorKind::NotFound, "automation not found")
        } else {
            e
        }
    })?;
    serde_json::from_str(&content)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

fn save_automation(
    id: Option<&str>,
    name: Option<&str>,
    mut workflow: serde_json::Value,
) -> io::Result<serde_json::Value> {
    let id = match id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(existing) => safe_automation_id(existing)?,
        None => new_automation_id(),
    };
    let name = name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            workflow
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("Untitled workflow")
        .to_string();

    if let Some(obj) = workflow.as_object_mut() {
        obj.insert("id".into(), json!(id));
        obj.insert("name".into(), json!(name));
        obj.insert("updated_at".into(), json!(now_rfc3339()));
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workflow must be a JSON object",
        ));
    }

    let path = automations_root()?.join("workflows").join(format!("{id}.json"));
    fs::write(
        &path,
        serde_json::to_string_pretty(&workflow)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
    )?;
    Ok(workflow)
}

fn delete_automation(id: &str) -> io::Result<()> {
    let id = safe_automation_id(id)?;
    let path = automations_root()?.join("workflows").join(format!("{id}.json"));
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn list_automation_runs(workflow_id: Option<&str>) -> io::Result<Vec<serde_json::Value>> {
    let dir = automations_root()?.join("runs");
    let mut runs = Vec::new();
    if !dir.exists() {
        return Ok(runs);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(filter) = workflow_id {
                let wid = value
                    .get("workflow_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if wid != filter {
                    continue;
                }
            }
            runs.push(value);
        }
    }
    runs.sort_by(|a, b| {
        let ab = b.get("started_at").and_then(|v| v.as_str()).unwrap_or("");
        let aa = a.get("started_at").and_then(|v| v.as_str()).unwrap_or("");
        ab.cmp(aa)
    });
    // Keep the list bounded for the UI.
    runs.truncate(50);
    Ok(runs)
}

fn save_automation_run(run: &serde_json::Value) -> io::Result<()> {
    let id = run
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "run missing id"))?;
    let id = safe_automation_id(id)?;
    let path = automations_root()?.join("runs").join(format!("{id}.json"));
    fs::write(
        path,
        serde_json::to_string_pretty(run)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
    )?;
    Ok(())
}

fn run_automation_once(payload: &AutomationRunRequest) -> io::Result<serde_json::Value> {
    let workflow = if let Some(wf) = &payload.workflow {
        wf.clone()
    } else if let Some(id) = payload.id.as_deref() {
        load_automation(id)?
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "provide workflow body or saved id",
        ));
    };

    let workflow_id = workflow
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("unsaved")
        .to_string();
    let workflow_name = workflow
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled workflow")
        .to_string();
    let actions = workflow
        .get("actions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let run_id = format!(
        "run_{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let started_at = now_rfc3339();
    let mut steps = Vec::new();
    let mut overall_ok = true;
    let mut context_snippets: Vec<String> = Vec::new();

    // Trigger is recorded as a synthetic first step (manual run always fires).
    let trigger_type = workflow
        .get("trigger")
        .and_then(|t| t.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("Manual");
    let trigger_value = workflow
        .get("trigger")
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    steps.push(json!({
        "node_id": "trigger",
        "title": format!("Trigger: {trigger_type}"),
        "type": "trigger",
        "status": "success",
        "output": if trigger_value.is_empty() {
            "Manual run started".to_string()
        } else {
            format!("{trigger_type}: {trigger_value}")
        },
        "error": null,
    }));

    for action in actions {
        let node_id = action
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("action")
            .to_string();
        let title = action
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Action")
            .to_string();
        let node_type = action
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let values = action
            .get("values")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let primary = values
            .first()
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let continue_on_error = action
            .get("settings")
            .and_then(|s| s.get("continueOnError"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let retry = action
            .get("settings")
            .and_then(|s| s.get("retryOnFailure"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let mut attempts = 0u32;
        let max_attempts = if retry { 3 } else { 1 };
        let (step_status, step_output, step_error) = loop {
            attempts += 1;
            match execute_automation_action(
                &node_type,
                &title,
                &primary,
                &values,
                &context_snippets,
                payload,
            ) {
                Ok(output) => break ("success", output, None),
                Err(err) => {
                    if attempts >= max_attempts {
                        break ("failed", String::new(), Some(err.to_string()));
                    }
                }
            }
        };

        if step_status == "success" && !step_output.is_empty() {
            context_snippets.push(format!("{title}: {step_output}"));
            // Cap context growth for later AI steps.
            if context_snippets.len() > 6 {
                context_snippets.remove(0);
            }
        }
        if step_status == "failed" {
            overall_ok = false;
        }

        steps.push(json!({
            "node_id": node_id,
            "title": title,
            "type": node_type,
            "status": step_status,
            "output": step_output,
            "error": step_error,
            "attempts": attempts,
        }));

        if step_status == "failed" && !continue_on_error {
            break;
        }
    }

    let finished_at = now_rfc3339();
    let run = json!({
        "id": run_id,
        "workflow_id": workflow_id,
        "workflow_name": workflow_name,
        "started_at": started_at,
        "finished_at": finished_at,
        "status": if overall_ok { "success" } else { "failed" },
        "steps": steps,
    });
    // Best-effort persistence — still return the run if write fails.
    let _ = save_automation_run(&run);
    Ok(run)
}

fn execute_automation_action(
    node_type: &str,
    title: &str,
    primary: &str,
    values: &[serde_json::Value],
    context: &[String],
    payload: &AutomationRunRequest,
) -> io::Result<String> {
    let kind = node_type.to_ascii_lowercase();
    // Normalize class-ish type names from the UI (ai-agent, bash, notify, …).
    let is_ai = kind.contains("ai")
        || kind.contains("agent")
        || kind.contains("summarize")
        || kind.contains("email")
        || kind == "simple-agent"
        || kind == "ai-agent";
    let is_notify = kind.contains("notify") || kind.contains("slack");
    let is_bash = kind.contains("bash") || kind.contains("shell");
    let is_http = kind.contains("http");

    if is_notify {
        let msg = if primary.is_empty() {
            format!("Notification: {title}")
        } else {
            primary.to_string()
        };
        return Ok(msg);
    }

    if is_http {
        return Ok(
            "HTTP nodes are saved but not executed in Phase A (use AI/bash for now).".into(),
        );
    }

    if is_bash {
        // Intentionally not executing arbitrary shell in Phase A for safety.
        return Ok(
            "Shell node recorded (execution disabled in Phase A — use AI Agent for tasks)."
                .into(),
        );
    }

    if is_ai || !primary.is_empty() {
        let mut prompt = if primary.is_empty() {
            format!(
                "You are running as an automation step titled \"{title}\". \
                 Complete this automation step and report what you did in under 12 bullet points."
            )
        } else {
            primary.to_string()
        };
        if !context.is_empty() {
            prompt.push_str("\n\n## Previous automation step outputs\n");
            for item in context {
                prompt.push_str("- ");
                prompt.push_str(item);
                prompt.push('\n');
            }
        }
        // Prefer shorter turns for automation steps unless user set max_turns.
        let max_turns = payload.max_turns.or(Some(8));
        let result = run_clawie_prompt(
            &prompt,
            payload.provider.as_deref(),
            payload.model.as_deref(),
            payload.openai_api_key.as_deref(),
            payload.anthropic_api_key.as_deref(),
            payload.gemini_api_key.as_deref(),
            payload.xai_api_key.as_deref(),
            payload.kimi_api_key.as_deref(),
            payload.openrouter_api_key.as_deref(),
            payload.nous_api_key.as_deref(),
            payload.openai_base_url.as_deref(),
            payload.gemini_base_url.as_deref(),
            payload.xai_base_url.as_deref(),
            payload.kimi_base_url.as_deref(),
            payload.lean_mode.as_deref(),
            max_turns,
            payload.token_budget,
        )?;
        let reply = result
            .get("reply")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if reply.is_empty() {
            Ok("Step finished with no text output.".into())
        } else {
            Ok(reply)
        }
    } else if kind.contains("routing") || kind.contains("iterator") || kind.contains("nested") {
        Ok(format!(
            "Step \"{title}\" skipped (type `{node_type}` not executed in Phase A)."
        ))
    } else {
        // Unknown node with no prompt — skip gracefully.
        let _ = values;
        Ok(format!(
            "Step \"{title}\" recorded (no runnable payload for type `{node_type}`)."
        ))
    }
}

fn clean_api_key(key: Option<&str>) -> Option<&str> {
    let key = key?.trim();
    if key.is_empty() || is_placeholder_api_key(key) {
        None
    } else {
        Some(key)
    }
}

fn inherited_api_key_is_placeholder(name: &str) -> bool {
    env::var(name)
        .map(|value| is_placeholder_api_key(value.trim()))
        .unwrap_or(false)
}

fn is_placeholder_api_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower == "dummy" || lower.contains("dummy") || lower.starts_with("test-")
}

fn host_is_loopback(headers: &str) -> bool {
    let Some(host) = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("host")
            .then(|| value.trim().to_ascii_lowercase())
    }) else {
        return false;
    };
    host == "localhost"
        || host.starts_with("localhost:")
        || host == "127.0.0.1"
        || host.starts_with("127.0.0.1:")
        || host == "[::1]"
        || host.starts_with("[::1]:")
        || host == "::1"
}

fn is_secret_setting_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("API_KEY")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.ends_with("_TOKEN")
}

fn redact_settings_secrets(settings: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut map) = settings else {
        return settings;
    };
    let secret_keys: Vec<String> = map
        .keys()
        .filter(|key| is_secret_setting_key(key))
        .cloned()
        .collect();
    for key in secret_keys {
        let configured = map
            .get(&key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|value| !value.trim().is_empty());
        map.remove(&key);
        map.insert(format!("{key}_configured"), json!(configured));
    }
    serde_json::Value::Object(map)
}

fn restrict_settings_file_permissions(config_home: &Path, settings_path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(config_home, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(settings_path, fs::Permissions::from_mode(0o600));
    }
}

fn write_html_response(stream: &mut TcpStream, body: &str) -> io::Result<()> {
    write_response(stream, "200 OK", "text/html; charset=utf-8", body)
}

fn write_json_response(stream: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    write_response(stream, status, "application/json; charset=utf-8", body)
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\ncache-control: no-store\r\nx-content-type-options: nosniff\r\nx-frame-options: DENY\r\ncontent-security-policy: default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn write_binary_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\ncache-control: public, max-age=3600\r\nx-content-type-options: nosniff\r\nx-frame-options: DENY\r\ncontent-security-policy: default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'\r\nconnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn clawie_mascot_png() -> Vec<u8> {
    let configured = env::var_os("CLAWIE_MASCOT_PATH").map(PathBuf::from);
    configured
        .into_iter()
        .find_map(|path| fs::read(path).ok())
        .unwrap_or_else(|| include_bytes!("../../../../../clawie-pixel-shrimp.png").to_vec())
}

fn open_browser(url: &str) -> io::Result<()> {
    let (program, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![url])
    } else if cfg!(target_os = "windows") {
        ("cmd", vec!["/C", "start", "", url])
    } else {
        ("xdg-open", vec![url])
    };
    Command::new(program).args(args).spawn().map(|_| ())
}

const WEB_UI_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width,initial-scale=1">
  <title>Clawie Session · Workspace</title>
  <link rel="icon" type="image/svg+xml" href="/icon.svg?v=shrimp">
  <link rel="manifest" href="/manifest.webmanifest">
  <meta name="theme-color" content="#09090b">
  <meta name="apple-mobile-web-app-capable" content="yes">
  <meta name="apple-mobile-web-app-title" content="Clawie">

  <style>
    :root {
      color-scheme: dark;
      --bg-main: #09090b;       /* Zinc 950 */
      --bg-sidebar: #0f0f11;    /* Sleek sidebar */
      --bg-card: #18181b;       /* Zinc 900 */
      --bg-input: #09090b;      /* Zinc 950 input */
      --bg-code: #050507;
      --header-bg: rgba(9, 9, 11, 0.8);
      --panel-overlay: rgba(0, 0, 0, 0.15);
      --subtle-bg: rgba(255, 255, 255, 0.02);
      --hover-bg: rgba(255, 255, 255, 0.04);
      --inline-code-bg: rgba(255, 255, 255, 0.06);
      --modal-backdrop: rgba(0, 0, 0, 0.6);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.25);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.5);
      --editor-text: #a9b1d6;
      --border: #27272a;        /* Zinc 800 */
      --border-hover: #3f3f46;  /* Zinc 700 */
      --text-primary: #f4f4f5;  /* Zinc 100 */
      --text-secondary: #d4d4d8;/* Zinc 300 */
      --text-muted: #71717a;    /* Zinc 500 */
      --text-disabled: #52525b; /* Zinc 600 */
      --accent-rgb: 249, 115, 22; /* Vibrant Orange RGB */
      --accent: rgb(var(--accent-rgb));
      --accent-hover: #ea580c;
      --accent-soft: rgba(var(--accent-rgb), 0.15);
      --ok: #10b981;            /* Emerald 500 */
      --warn: #f59e0b;          /* Amber 500 */
      --radius-lg: 12px;
      --radius-md: 8px;
      --radius-sm: 6px;
      --font-ui: "Inter", system-ui, -apple-system, sans-serif;
      --font-code: "JetBrains Mono", ui-monospace, monospace;
    }

    :root[data-app-theme="light"] {
      color-scheme: light;
      --bg-main: #f8fafc;
      --bg-sidebar: #ffffff;
      --bg-card: #ffffff;
      --bg-input: #f8fafc;
      --bg-code: #f1f5f9;
      --header-bg: rgba(255, 255, 255, 0.88);
      --panel-overlay: rgba(15, 23, 42, 0.04);
      --subtle-bg: rgba(15, 23, 42, 0.03);
      --hover-bg: rgba(15, 23, 42, 0.06);
      --inline-code-bg: rgba(15, 23, 42, 0.07);
      --modal-backdrop: rgba(15, 23, 42, 0.28);
      --panel-shadow: 0 12px 30px rgba(15, 23, 42, 0.08);
      --modal-shadow: 0 20px 40px rgba(15, 23, 42, 0.18);
      --editor-text: #1e293b;
      --border: #e2e8f0;
      --border-hover: #cbd5e1;
      --text-primary: #0f172a;
      --text-secondary: #334155;
      --text-muted: #64748b;
      --text-disabled: #94a3b8;
    }

    :root[data-app-theme="graphite"] {
      color-scheme: dark;
      --bg-main: #111113;
      --bg-sidebar: #18181a;
      --bg-card: #202024;
      --bg-input: #151518;
      --bg-code: #0c0c0e;
      --header-bg: rgba(24, 24, 26, 0.86);
      --panel-overlay: rgba(255, 255, 255, 0.04);
      --subtle-bg: rgba(255, 255, 255, 0.03);
      --hover-bg: rgba(255, 255, 255, 0.06);
      --inline-code-bg: rgba(255, 255, 255, 0.08);
      --modal-backdrop: rgba(0, 0, 0, 0.62);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.28);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.5);
      --editor-text: #d4d4d8;
      --border: #34343a;
      --border-hover: #52525b;
      --text-primary: #fafafa;
      --text-secondary: #d4d4d8;
      --text-muted: #a1a1aa;
      --text-disabled: #71717a;
    }

    :root[data-app-theme="contrast"] {
      color-scheme: dark;
      --bg-main: #000000;
      --bg-sidebar: #050505;
      --bg-card: #090909;
      --bg-input: #000000;
      --bg-code: #000000;
      --header-bg: rgba(0, 0, 0, 0.92);
      --panel-overlay: rgba(255, 255, 255, 0.06);
      --subtle-bg: rgba(255, 255, 255, 0.04);
      --hover-bg: rgba(255, 255, 255, 0.1);
      --inline-code-bg: rgba(255, 255, 255, 0.1);
      --modal-backdrop: rgba(0, 0, 0, 0.78);
      --panel-shadow: none;
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.72);
      --editor-text: #f8fafc;
      --border: #525252;
      --border-hover: #a3a3a3;
      --text-primary: #ffffff;
      --text-secondary: #f5f5f5;
      --text-muted: #d4d4d4;
      --text-disabled: #a3a3a3;
    }

    * { box-sizing: border-box; margin: 0; padding: 0; }

    body {
      background: var(--bg-main);
      color: var(--text-primary);
      font-family: var(--font-ui);
      font-size: 14px;
      line-height: 1.5;
      min-height: 100vh;
      overflow: hidden;
      -webkit-font-smoothing: antialiased;
    }

    /* Layout structure */
    .app {
      display: flex;
      height: 100vh;
      overflow: hidden;
    }

    @media (max-width: 980px) {
      .right-sidebar {
        display: none !important;
      }
      #toggle-folders-btn {
        display: none !important;
      }
    }

    /* Sidebar Styling */
    .sidebar {
      background: var(--bg-sidebar);
      border-right: 1px solid var(--border);
      padding: 1.5rem 1.25rem;
      display: flex;
      flex-direction: column;
      gap: 1.25rem;
      overflow: hidden;
      width: 260px;
      flex: none;
      transition: width 0.25s cubic-bezier(0.4, 0, 0.2, 1), padding 0.25s cubic-bezier(0.4, 0, 0.2, 1), border-color 0.25s ease;
    }

    .sidebar.collapsed {
      width: 0 !important;
      padding-left: 0 !important;
      padding-right: 0 !important;
      border-right-width: 0 !important;
    }

    .sidebar > *, .right-sidebar > * {
      transition: opacity 0.15s ease;
    }

    .sidebar.collapsed > *, .right-sidebar.collapsed > * {
      opacity: 0 !important;
      pointer-events: none !important;
    }

    #file-sidebar-content, .custom-sidebar-content {
      display: flex;
      flex: 1;
      min-height: 0;
      flex-direction: column;
      gap: 1.25rem;
    }

    .custom-sidebar-content {
      overflow-y: auto;
    }

    .custom-sidebar-card {
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      background: rgba(255, 255, 255, 0.025);
      padding: 0.8rem;
    }

    .custom-sidebar-card h3 {
      margin: 0 0 0.4rem;
      font-size: 0.78rem;
      color: var(--text-primary);
    }

    .custom-sidebar-card p, .custom-sidebar-empty {
      margin: 0;
      white-space: pre-wrap;
      font-size: 0.75rem;
      line-height: 1.45;
      color: var(--text-secondary);
    }

    .sidebar-title {
      display: flex;
      align-items: center;
      justify-content: space-between;
    }

    .sidebar-title h2 {
      font-size: 0.75rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.08em;
      color: var(--text-muted);
    }

    .icon-btn-circle {
      width: 28px;
      height: 28px;
      border-radius: 50%;
      border: 1px solid var(--border);
      background: var(--bg-card);
      color: var(--text-secondary);
      display: grid;
      place-items: center;
      cursor: pointer;
      transition: all 0.15s ease;
    }

    .icon-btn-circle:hover {
      border-color: var(--border-hover);
      color: var(--text-primary);
      background: var(--border-hover);
    }

    #current-folder {
      font-size: 0.75rem;
      color: var(--text-muted);
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      padding: 0.4rem 0.6rem;
      background: var(--subtle-bg);
      border: 1px solid var(--border);
      border-radius: var(--radius-sm);
      display: flex;
      align-items: center;
      gap: 0.4rem;
    }

    .file-list {
      flex: 1;
      display: flex;
      flex-direction: column;
      gap: 0.25rem;
      overflow-y: auto;
    }

    .file-list::-webkit-scrollbar {
      width: 4px;
    }
    .file-list::-webkit-scrollbar-thumb {
      background: var(--border);
      border-radius: 2px;
    }

    .file {
      width: 100%;
      background: transparent;
      border: none;
      border-left: 3px solid transparent;
      color: var(--text-secondary);
      padding: 0.5rem 0.75rem;
      text-align: left;
      border-radius: var(--radius-md);
      cursor: pointer;
      font-family: var(--font-code);
      font-size: 0.8rem;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      display: flex;
      align-items: center;
      gap: 0.5rem;
      transition: background 0.12s ease, border-color 0.12s ease, color 0.12s ease;
    }
    .file:hover {
      background: var(--hover-bg);
      color: var(--text-primary);
    }
    .file.active {
      background: var(--accent-soft);
      border-left-color: var(--accent);
      color: var(--text-primary);
      font-weight: 600;
    }
    .file .file-ext {
      margin-left: auto;
      font-size: 0.65rem;
      color: var(--text-muted);
      text-transform: uppercase;
      letter-spacing: 0.04em;
      padding-left: 0.5rem;
    }

    .hint {
      font-size: 0.75rem;
      color: var(--text-muted);
      text-align: center;
      padding: 1rem 0;
    }

    /* Workspace Content Area */
    .workspace {
      display: flex;
      flex-direction: column;
      height: 100vh;
      overflow: hidden;
      background: radial-gradient(circle at top right, rgba(var(--accent-rgb), 0.03), transparent 45%), var(--bg-main);
      flex: 1;
      min-width: 0;
    }

    header {
      height: 56px;
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 0 2rem;
      background: var(--header-bg);
      backdrop-filter: blur(8px);
      flex: none;
    }

    .top-brand {
      font-weight: 700;
      font-size: 0.85rem;
      letter-spacing: 0.1em;
      color: var(--text-primary);
      display: flex;
      align-items: center;
      gap: 0.5rem;
    }

    .brand-dot {
      width: 6px;
      height: 6px;
      border-radius: 50%;
      background: var(--accent-hover);
      box-shadow: 0 0 6px var(--accent-hover);
    }

    .plan-pill {
      font-size: 0.75rem;
      color: var(--text-muted);
      padding: 0.25rem 0.75rem;
      border: 1px solid var(--border);
      border-radius: 99px;
      background: var(--subtle-bg);
    }

    .plan-pill strong {
      color: var(--text-secondary);
      font-weight: 600;
    }

    .view-switch {
      display: flex;
      align-items: center;
      gap: 0.25rem;
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      background: var(--subtle-bg);
      padding: 0.2rem;
    }

    .view-tab {
      border: 0;
      background: transparent;
      color: var(--text-muted);
      border-radius: var(--radius-sm);
      padding: 0.35rem 0.7rem;
      font: 700 0.72rem var(--font-ui);
      cursor: pointer;
      transition: background 0.15s ease, color 0.15s ease;
    }

    .view-tab:hover {
      color: var(--text-secondary);
      background: var(--hover-bg);
    }

    .view-tab.active {
      color: #ffffff;
      background: var(--accent);
    }

    .status-pill {
      font-size: 0.75rem;
      color: #ffffff;
      padding: 0.35rem 0.75rem;
      border: 1px solid var(--border);
      border-radius: var(--radius-sm);
      background: var(--subtle-bg);
      max-width: 250px;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      transition: all 0.2s ease;
    }

    .status-pill.idle {
      color: #ffffff;
    }

    .status-pill.busy,
    .status-pill.thinking,
    .status-pill.uploading,
    .status-pill.listening {
      border-color: rgba(var(--accent-rgb), 0.35);
      background: rgba(var(--accent-rgb), 0.08);
      color: var(--accent-hover);
    }

    .status-pill.unsaved {
      border-color: rgba(245, 158, 11, 0.25);
      background: rgba(245, 158, 11, 0.05);
      color: var(--warn);
    }

    .status-pill.saved {
      border-color: rgba(16, 185, 129, 0.25);
      background: rgba(16, 185, 129, 0.05);
      color: var(--ok);
    }

    .status-pill.error {
      border-color: rgba(239, 68, 68, 0.35);
      background: rgba(239, 68, 68, 0.08);
      color: #ef4444;
    }

    /* Main view container */
    main {
      flex: 1;
      overflow: hidden;
      padding: 1.5rem;
      display: flex;
      flex-direction: column;
      align-items: center;
    }

    .workspace-content-wrap {
      width: 100%;
      max-width: 1600px;
      height: 100%;
      display: flex;
      flex-direction: row;
      gap: 0;
      min-height: 0;
      align-items: stretch;
    }

    .workspace-content-wrap .chat-panel {
      flex: 0 0 var(--code-chat-width, 42%);
      width: var(--code-chat-width, 42%);
      max-width: 70%;
      min-width: 280px;
    }

    .workspace-content-wrap .editor-panel {
      flex: 1 1 auto;
      min-width: 280px;
      height: auto !important;
    }

    .code-split-handle {
      flex: 0 0 8px;
      cursor: col-resize;
      position: relative;
      z-index: 5;
      background: transparent;
    }
    .code-split-handle::after {
      content: "";
      position: absolute;
      top: 12%;
      bottom: 12%;
      left: 3px;
      width: 2px;
      border-radius: 99px;
      background: var(--border);
      transition: background 0.15s ease, box-shadow 0.15s ease;
    }
    .code-split-handle:hover::after,
    .code-split-handle.dragging::after {
      background: var(--accent);
      box-shadow: 0 0 0 3px var(--accent-soft);
    }

    .code-context-strip {
      width: 100%;
      max-width: 1600px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.75rem;
      padding: 0.35rem 0.15rem 0.85rem;
      font-size: 0.72rem;
      color: var(--text-muted);
      flex: none;
    }
    .code-context-strip strong {
      color: var(--text-secondary);
      font-weight: 600;
    }
    .code-context-strip .ctx-sep {
      opacity: 0.45;
      margin: 0 0.35rem;
    }
    .code-context-strip .ctx-ready {
      color: var(--ok);
    }

    @media (max-width: 1200px) {
      .workspace-content-wrap {
        flex-direction: column;
        overflow-y: auto;
      }
      .workspace-content-wrap .chat-panel,
      .workspace-content-wrap .editor-panel {
        width: 100% !important;
        max-width: none;
        min-width: 0;
        flex: none;
      }
      .workspace-content-wrap .editor-panel {
        height: 450px !important;
      }
      .code-split-handle {
        display: none;
      }
    }

    .instance-page,
    .automations-page {
      width: 100%;
      max-width: 1400px;
      height: 100%;
    }

    .instance-page {
      display: grid;
      grid-template-columns: minmax(0, 1fr) 320px;
      gap: 1rem;
    }

    .instance-page[hidden], .workspace-content-wrap[hidden], .automations-page[hidden] {
      display: none !important;
    }

    .automations-page {
      display: block;
    }

    .automations-coming-soon {
      width: min(520px, 100%);
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      background: var(--bg-card);
      box-shadow: var(--panel-shadow);
      padding: 3rem 2rem;
      text-align: center;
    }

    .automations-emoji {
      font-size: 4rem;
      line-height: 1;
      margin-bottom: 1rem;
    }

    .automations-coming-soon h2 {
      margin: 0;
      color: var(--text-primary);
      font-size: 1.35rem;
      letter-spacing: 0;
    }

    .automations-coming-soon p {
      margin: 0.5rem 0 0;
      color: var(--text-muted);
      font-size: 0.9rem;
    }

    .instance-stage {
      border: 4px solid #111827;
      border-radius: 0;
      overflow: hidden;
      background: #101827;
      box-shadow: 0 0 0 4px #303044, 0 18px 0 rgba(0,0,0,0.28), var(--panel-shadow);
      min-height: 0;
      display: flex;
      flex-direction: column;
    }

    .instance-titlebar {
      height: 36px;
      background: #26262b;
      border-bottom: 1px solid #16161a;
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 0 0.85rem;
      font: 700 0.72rem var(--font-ui);
      letter-spacing: 0.08em;
      text-transform: uppercase;
      color: #d4d4d8;
      text-shadow: 2px 2px 0 #000000;
    }

    .zoom-stack {
      display: flex;
      gap: 0.35rem;
    }

    .zoom-btn {
      width: 26px;
      height: 26px;
      padding: 0;
      border: 2px solid #52526a;
      background: #232336;
      color: #f4f4f5;
      display: grid;
      place-items: center;
      font: 700 1rem var(--font-ui);
      box-shadow: inset 0 -2px 0 rgba(0,0,0,0.35);
      cursor: pointer;
      user-select: none;
    }

    .zoom-btn:hover {
      background: #303044;
      border-color: #71718a;
    }

    .zoom-btn:disabled {
      opacity: 0.45;
      cursor: not-allowed;
    }

    .pixel-map {
      flex: 1;
      min-height: 520px;
      position: relative;
      image-rendering: pixelated;
      background:
        radial-gradient(circle at 70% 18%, rgba(251, 191, 36, 0.16) 0 2px, transparent 3px 100%) 0 0 / 48px 48px,
        linear-gradient(90deg, rgba(0,0,0,0.12) 1px, transparent 1px) 0 0 / 32px 32px,
        linear-gradient(rgba(0,0,0,0.12) 1px, transparent 1px) 0 0 / 32px 32px,
        linear-gradient(90deg, #9a642d 0 52%, #202b3d 52% 100%);
      overflow: auto;
      cursor: grab;
      --instance-zoom: 1;
    }

    .instance-room-grid {
      position: absolute;
      inset: 16px;
      display: grid;
      grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
      grid-auto-rows: minmax(210px, 1fr);
      gap: 14px;
      z-index: 5;
      overflow: auto;
      padding: 2px;
      transform: scale(var(--instance-zoom));
      transform-origin: top left;
      width: calc((100% - 32px) / var(--instance-zoom));
      height: calc((100% - 32px) / var(--instance-zoom));
    }

    .instance-room-grid::-webkit-scrollbar {
      width: 8px;
      height: 8px;
    }

    .instance-room-grid::-webkit-scrollbar-thumb {
      background: #303044;
      border: 2px solid #111827;
    }

    .instance-room {
      position: relative;
      min-height: 210px;
      border: 4px solid #111827;
      background:
        linear-gradient(90deg, rgba(80,44,18,0.28) 1px, transparent 1px) 0 0 / 28px 28px,
        linear-gradient(rgba(80,44,18,0.28) 1px, transparent 1px) 0 0 / 28px 28px,
        var(--room-floor, #9a642d);
      box-shadow:
        inset 0 0 0 3px rgba(255,255,255,0.08),
        0 6px 0 rgba(0,0,0,0.26);
      overflow: hidden;
    }

    .instance-room:nth-child(3n + 2) {
      --room-floor: #3e7894;
    }

    .instance-room:nth-child(3n + 3) {
      --room-floor: #eadfd8;
    }

    .instance-room.closed {
      filter: grayscale(0.55) brightness(0.78);
    }

    .instance-room.closed .status-beacon {
      background: #ef4444;
      box-shadow: 0 0 0 4px rgba(239,68,68,0.18), 0 0 18px #ef4444;
      animation: none;
    }

    .instance-room-title {
      position: absolute;
      top: 8px;
      left: 8px;
      right: 8px;
      z-index: 12;
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
      background: #111827;
      border: 2px solid #f8fafc;
      color: #f8fafc;
      padding: 3px 6px;
      font: 700 10px var(--font-code);
      text-shadow: 1px 1px 0 #000000;
      overflow: hidden;
    }

    .instance-room-title span {
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    .instance-room-title small {
      color: #86efac;
      font: inherit;
      flex: none;
    }

    .instance-room.closed .instance-room-title small {
      color: #fca5a5;
    }

    .task-box {
      position: absolute;
      width: 22px;
      height: 18px;
      background: #fbbf24;
      border: 3px solid #7c2d12;
      box-shadow: inset 0 5px 0 rgba(255,255,255,0.28), 0 3px 0 rgba(0,0,0,0.26);
      z-index: 20;
      animation: task-pop 1.25s ease-in-out infinite;
    }

    .task-box::after {
      content: "";
      position: absolute;
      left: 4px;
      top: 5px;
      width: 8px;
      height: 4px;
      background: #7c2d12;
      box-shadow: 8px 0 0 #7c2d12;
    }

    .task-box.two {
      animation-delay: 0.18s;
    }

    .task-box.three {
      animation-delay: 0.36s;
    }

    @keyframes task-pop {
      0%, 100% { transform: translateY(0); opacity: 0.72; }
      45% { transform: translateY(-8px); opacity: 1; }
    }

    .pixel-map::after {
      content: "";
      position: absolute;
      inset: 0;
      pointer-events: none;
      background:
        linear-gradient(rgba(255,255,255,0.035) 50%, rgba(0,0,0,0.035) 50%) 0 0 / 100% 4px,
        linear-gradient(90deg, rgba(255,255,255,0.018) 50%, rgba(0,0,0,0.018) 50%) 0 0 / 4px 100%;
      mix-blend-mode: soft-light;
      z-index: 40;
    }

    .pixel-room {
      position: absolute;
      border: 4px solid #111827;
      box-shadow: inset 0 0 0 2px rgba(255,255,255,0.08);
      overflow: hidden;
    }

    .pixel-room.code {
      left: 0;
      top: 0;
      width: 52%;
      height: 100%;
      background:
        linear-gradient(90deg, rgba(80,44,18,0.3) 1px, transparent 1px) 0 0 / 32px 32px,
        linear-gradient(rgba(80,44,18,0.3) 1px, transparent 1px) 0 0 / 32px 32px,
        #9a642d;
      border-left: 0;
      border-top: 0;
      border-bottom: 0;
    }

    .pixel-room.ops {
      right: 0;
      top: 0;
      width: 48%;
      height: 38%;
      background:
        linear-gradient(90deg, rgba(167,139,122,0.28) 1px, transparent 1px) 0 0 / 42px 42px,
        linear-gradient(rgba(167,139,122,0.28) 1px, transparent 1px) 0 0 / 42px 42px,
        #eadfd8;
      border-top: 0;
      border-right: 0;
    }

    .pixel-room.lounge {
      right: 0;
      bottom: 0;
      width: 48%;
      height: 62%;
      background:
        linear-gradient(90deg, rgba(20, 58, 77, 0.22) 1px, transparent 1px) 0 0 / 32px 32px,
        linear-gradient(rgba(20, 58, 77, 0.22) 1px, transparent 1px) 0 0 / 32px 32px,
        #3e7894;
      border-right: 0;
      border-bottom: 0;
    }

    .bookshelf, .desk, .server-rack, .coffee-table, .sofa, .plant, .agent, .status-beacon, .monitor {
      position: absolute;
      image-rendering: pixelated;
    }

    .bookshelf {
      width: 120px;
      height: 42px;
      background: #7b4a25;
      border: 3px solid #3b2418;
      box-shadow: inset 0 12px 0 #b8793d, inset 0 20px 0 #3b2418;
    }

    .bookshelf::after {
      content: "";
      position: absolute;
      left: 12px;
      top: 18px;
      width: 88px;
      height: 12px;
      background: repeating-linear-gradient(90deg, #d7e7ff 0 5px, #5c6fb1 5px 9px, #2dd4bf 9px 13px, #f8fafc 13px 18px);
    }

    .desk {
      width: 128px;
      height: 58px;
      background: #8b4f18;
      border: 4px solid #3b2418;
      box-shadow: inset 0 12px 0 #bd7a2c;
    }

    .monitor {
      width: 42px;
      height: 30px;
      background: #20243a;
      border: 4px solid #d9e2f2;
      box-shadow: inset 0 0 0 4px #5aa7e8;
    }

    .monitor::after {
      content: "";
      position: absolute;
      left: 8px;
      top: 6px;
      width: 18px;
      height: 8px;
      background: linear-gradient(90deg, #93c5fd 0 40%, #22d3ee 40% 70%, #f8fafc 70%);
      box-shadow: 0 10px 0 -2px #1e293b;
    }

    .instance-monitor {
      cursor: pointer;
      z-index: 18;
    }

    .instance-monitor:hover {
      filter: brightness(1.25) saturate(1.25);
      box-shadow: inset 0 0 0 4px #5aa7e8, 0 0 0 4px rgba(251,191,36,0.45);
    }

    .agent {
      width: 38px;
      height: 52px;
      border-radius: 0;
      background: var(--shirt, #1f2937);
      border: 4px solid #0f172a;
      box-shadow:
        inset 0 10px 0 rgba(255,255,255,0.16),
        inset 0 -8px 0 rgba(0,0,0,0.24),
        0 4px 0 rgba(0,0,0,0.28);
      cursor: grab;
      touch-action: none;
      z-index: 22;
      transition: filter 0.12s ease, transform 0.12s ease;
    }

    .agent::before {
      content: "";
      position: absolute;
      left: 3px;
      top: -24px;
      width: 24px;
      height: 24px;
      border-radius: 0;
      background:
        linear-gradient(var(--hair, #2f1c12) 0 6px, transparent 6px),
        linear-gradient(90deg, transparent 0 6px, #111827 6px 10px, transparent 10px 16px, #111827 16px 20px, transparent 20px),
        linear-gradient(var(--skin, #f4c7a1), var(--skin, #f4c7a1));
      border: 4px solid #0f172a;
      box-shadow:
        inset 0 -5px 0 rgba(0,0,0,0.12),
        4px 0 0 var(--hair, #2f1c12),
        -4px 0 0 var(--hair, #2f1c12);
    }

    .agent::after {
      content: attr(data-name);
      position: absolute;
      left: 50%;
      top: 58px;
      transform: translateX(-50%);
      background: #111827;
      border: 2px solid #f8fafc;
      color: #f8fafc;
      padding: 1px 5px;
      font: 700 9px var(--font-code);
      line-height: 1.2;
      text-shadow: 1px 1px 0 #000000;
      white-space: nowrap;
      opacity: 0;
      pointer-events: none;
    }

    .agent:hover,
    .agent.dragging {
      filter: saturate(1.3) brightness(1.08);
      transform: translateY(-2px);
      z-index: 35;
    }

    .agent:hover::after,
    .agent.dragging::after {
      opacity: 1;
    }

    .agent.dragging {
      cursor: grabbing;
      box-shadow:
        inset 0 10px 0 rgba(255,255,255,0.16),
        inset 0 -8px 0 rgba(0,0,0,0.24),
        0 0 0 4px rgba(251,191,36,0.45),
        0 8px 0 rgba(0,0,0,0.36);
    }

    .agent.red { --shirt: #a43f4f; --hair: #2f1c12; --skin: #c98a64; }
    .agent.blue { --shirt: #2b5f8f; --hair: #111827; --skin: #f2c9a5; }
    .agent.gold { --shirt: #b7791f; --hair: #d08b36; --skin: #f0b889; }
    .agent.green { --shirt: #1f8a5b; --hair: #4b2b18; --skin: #d99b75; }
    .agent.violet { --shirt: #6d4bb3; --hair: #23122f; --skin: #b9826a; }

    .agent.robot-agent {
      --shirt: #475569;
      background: #475569;
      border: 4px solid #0f172a;
      box-shadow: inset 0 10px 0 rgba(255,255,255,0.2), inset 0 -8px 0 rgba(0,0,0,0.3);
    }
    .agent.robot-agent::after {
      opacity: 1;
      border-color: #94a3b8;
    }
    .instance-room.closed .status-beacon { background: #64748b; box-shadow: none; }
    .agent.robot-agent::before {
      background: #64748b !important;
      border: 4px solid #0f172a;
      box-shadow: none !important;
      background-image: radial-gradient(circle at 4px 6px, #22c55e 2px, transparent 2px), radial-gradient(circle at 12px 6px, #22c55e 2px, transparent 2px) !important;
    }

    .server-rack {
      width: 56px;
      height: 86px;
      background: #cbd5e1;
      border: 4px solid #64748b;
      box-shadow: inset 0 14px 0 #94a3b8, inset 0 35px 0 #1f2937;
    }

    .server-rack::after {
      content: "";
      position: absolute;
      left: 10px;
      top: 43px;
      width: 34px;
      height: 20px;
      background: repeating-linear-gradient(90deg, #ef4444 0 5px, #22c55e 5px 10px, #e5e7eb 10px 15px);
    }

    .coffee-table {
      width: 112px;
      height: 64px;
      background: #b8793d;
      border: 4px solid #6b3b18;
    }

    .sofa {
      width: 96px;
      height: 62px;
      background: #be6f86;
      border: 4px solid #7f3f56;
    }

    .plant {
      width: 22px;
      height: 34px;
      background: #f8fafc;
      border: 3px solid #64748b;
    }

    .plant::before {
      content: "";
      position: absolute;
      left: -12px;
      top: -34px;
      width: 44px;
      height: 38px;
      background: repeating-linear-gradient(60deg, transparent 0 8px, #2f9e66 8px 14px, transparent 14px 22px);
    }

    .status-beacon {
      width: 14px;
      height: 14px;
      border-radius: 50%;
      background: #22c55e;
      box-shadow: 0 0 0 4px rgba(34,197,94,0.18), 0 0 18px #22c55e;
      animation: pulse 1.4s ease-in-out infinite;
    }

    @keyframes pulse {
      0%, 100% { transform: scale(1); opacity: 0.9; }
      50% { transform: scale(1.22); opacity: 1; }
    }

    .instance-panel {
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      background: var(--bg-card);
      box-shadow: var(--panel-shadow);
      overflow: hidden;
      display: flex;
      flex-direction: column;
      min-height: 0;
    }

    .instance-panel-header {
      padding: 1rem;
      border-bottom: 1px solid var(--border);
      background: var(--panel-overlay);
    }

    .instance-panel-header h2 {
      font-size: 0.9rem;
      margin-bottom: 0.2rem;
    }

    .instance-panel-header p {
      color: var(--text-muted);
      font-size: 0.75rem;
    }

    .instance-metrics {
      padding: 1rem;
      display: grid;
      gap: 0.75rem;
      overflow-y: auto;
    }

    .metric-row {
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      padding: 0.75rem;
      background: var(--subtle-bg);
    }

    .metric-label {
      color: var(--text-muted);
      font-size: 0.68rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      margin-bottom: 0.25rem;
    }

    .metric-value {
      color: var(--text-primary);
      font: 600 0.88rem var(--font-code);
      overflow-wrap: anywhere;
    }

    .metric-value.live {
      color: var(--ok);
    }

    .instance-list-header {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.5rem;
    }

    .instance-refresh {
      border: 1px solid var(--border);
      background: var(--bg-input);
      color: var(--text-secondary);
      border-radius: var(--radius-sm);
      padding: 0.25rem 0.5rem;
      font: 700 0.65rem var(--font-ui);
      cursor: pointer;
    }

    .instance-refresh:hover {
      border-color: var(--border-hover);
      color: var(--text-primary);
    }

    .process-list {
      display: grid;
      gap: 0.5rem;
    }

    .process-card {
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      background: var(--subtle-bg);
      padding: 0.65rem;
      display: grid;
      gap: 0.35rem;
    }

    .process-card.current {
      border-color: rgba(16,185,129,0.45);
      background: rgba(16,185,129,0.07);
    }

    .process-top {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.5rem;
      font: 700 0.76rem var(--font-ui);
    }

    .process-kind {
      color: var(--text-primary);
    }

    .process-pid {
      color: var(--text-muted);
      font-family: var(--font-code);
      font-size: 0.7rem;
    }

    .process-command {
      color: var(--text-muted);
      font: 0.68rem var(--font-code);
      line-height: 1.35;
      overflow-wrap: anywhere;
    }

    .process-empty {
      color: var(--text-muted);
      font-size: 0.75rem;
      text-align: center;
      padding: 0.8rem;
      border: 1px dashed var(--border);
      border-radius: var(--radius-md);
    }

    .agent-menu {
      position: fixed;
      z-index: 20000;
      min-width: 190px;
      background: #111827;
      border: 2px solid #f8fafc;
      box-shadow: 4px 4px 0 rgba(0,0,0,0.45);
      padding: 0.25rem;
    }

    .agent-menu[hidden] {
      display: none;
    }

    .agent-menu button {
      width: 100%;
      border: 0;
      background: transparent;
      color: #f8fafc;
      text-align: left;
      font: 700 0.72rem var(--font-ui);
      padding: 0.45rem 0.55rem;
      cursor: pointer;
    }

    .agent-menu button:hover {
      background: #1f2937;
    }

    .agent-menu button.danger {
      color: #fca5a5;
    }

    @media (max-width: 1100px) {
      header {
        padding: 0 0.75rem;
        gap: 0.5rem;
      }
      .plan-pill, .usage-container {
        display: none !important;
      }
      .instance-page {
        grid-template-columns: 1fr;
        overflow-y: auto;
      }
      .pixel-map {
        min-height: 420px;
      }
    }

    .welcome {
      text-align: center;
      margin-bottom: 0.5rem;
    }

    .welcome h1 {
      font-size: 1.75rem;
      font-weight: 700;
      color: var(--text-primary);
      letter-spacing: -0.02em;
    }

    .welcome h1 span.name {
      color: var(--accent-hover);
    }

    .welcome p {
      font-size: 0.85rem;
      color: var(--text-muted);
      margin-top: 0.25rem;
    }

    /* Code formatting styles in chat messages */
    .code-block {
      background: var(--bg-code);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      margin: 0.55rem 0 0.35rem;
      overflow: hidden;
      font-family: var(--font-code);
      font-size: 0.78rem;
      box-shadow: inset 3px 0 0 rgba(var(--accent-rgb), 0.45);
    }
    .code-header {
      background: rgba(255,255,255,0.03);
      padding: 0.35rem 0.75rem;
      font-size: 0.68rem;
      font-weight: 600;
      color: var(--text-muted);
      border-bottom: 1px solid var(--border);
      text-transform: lowercase;
      letter-spacing: 0.02em;
    }
    .code-block code {
      display: block;
      padding: 0.75rem;
      overflow-x: auto;
      white-space: pre;
      color: var(--editor-text);
      border-left: 1px solid transparent;
    }
    .code-line-count {
      color: var(--text-muted);
      font-weight: 500;
      margin-left: 0.35rem;
    }
    code {
      background: var(--inline-code-bg);
      padding: 0.1rem 0.3rem;
      border-radius: 4px;
      font-family: var(--font-code);
      font-size: 0.8rem;
    }
    .message strong {
      color: var(--text-primary);
      font-weight: 600;
    }

    input, select {
      background: var(--bg-input);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      color: var(--text-primary);
      font-family: inherit;
      font-size: 0.8rem;
      padding: 0.5rem 0.75rem;
      outline: none;
      transition: all 0.15s ease;
    }

    input:focus, select:focus {
      border-color: var(--accent-hover);
      box-shadow: 0 0 0 2px rgba(var(--accent-rgb), 0.2);
    }

    /* Right Sidebar Styling */
    .right-sidebar {
      background: var(--bg-sidebar);
      border-left: 1px solid var(--border);
      padding: 1.5rem 0.85rem;
      display: flex;
      flex-direction: column;
      gap: 1rem;
      overflow: hidden;
      width: 200px;
      flex: none;
      transition: width 0.25s cubic-bezier(0.4, 0, 0.2, 1), padding 0.25s cubic-bezier(0.4, 0, 0.2, 1), border-color 0.25s ease;
    }

    .right-sidebar.collapsed {
      width: 0 !important;
      padding-left: 0 !important;
      padding-right: 0 !important;
      border-left-width: 0 !important;
    }

    .right-sidebar h2 {
      font-size: 0.7rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.08em;
      color: var(--text-muted);
    }

    #location-preset {
      width: 100%;
      background: var(--bg-input);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      color: var(--text-primary);
      font-family: inherit;
      font-size: 0.75rem;
      outline: none;
      overflow-y: auto;
      height: 180px;
      padding: 0.25rem;
    }

    #location-preset option {
      padding: 0.35rem 0.5rem;
      border-radius: var(--radius-sm);
      cursor: pointer;
      font-size: 0.75rem;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }

    #location-preset option:hover {
      background: var(--hover-bg);
      color: var(--text-primary);
    }

    #location-preset option:checked {
      background: var(--accent-soft);
      color: var(--text-primary);
    }

    #location-path {
      font-size: 0.75rem;
      padding: 0.4rem 0.6rem;
      width: 100%;
    }

    /* Chat Interface Styling */
    .chat-panel {
      border: 1px solid var(--border);
      background: var(--bg-card);
      border-radius: var(--radius-lg);
      flex: 1;
      min-height: 0;
      display: flex;
      flex-direction: column;
      overflow: hidden;
      box-shadow: var(--panel-shadow);
    }

    .chat-messages {
      flex: 1;
      overflow-y: auto;
      padding: 1.1rem 1.15rem 1.25rem;
      display: flex;
      flex-direction: column;
      gap: 0.85rem;
      scroll-behavior: smooth;
      background:
        radial-gradient(circle at top left, rgba(var(--accent-rgb), 0.04), transparent 42%),
        var(--bg-card);
    }

    .chat-messages::-webkit-scrollbar {
      width: 6px;
    }
    .chat-messages::-webkit-scrollbar-thumb {
      background: var(--border);
      border-radius: 3px;
    }

    .message {
      max-width: min(92%, 560px);
      padding: 0.7rem 0.9rem;
      border-radius: 12px;
      line-height: 1.55;
      font-size: 0.85rem;
      display: flex;
      flex-direction: column;
      gap: 0.35rem;
      animation: msgIn 0.18s ease-out;
    }
    @keyframes msgIn {
      from { opacity: 0; transform: translateY(4px); }
      to { opacity: 1; transform: none; }
    }

    .message-label {
      font-size: 0.62rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      color: var(--text-muted);
    }

    .message-meta {
      font-size: 0.65rem;
      color: var(--text-muted);
      margin-top: 0.15rem;
    }

    .message-body {
      color: inherit;
    }
    .message-body ul.md-stack {
      margin: 0.25rem 0 0;
      padding-left: 1.1rem;
      display: flex;
      flex-direction: column;
      gap: 0.35rem;
    }
    .message-body ul.md-stack li {
      padding-left: 0.15rem;
    }
    .message-body p {
      margin: 0 0 0.45rem;
    }
    .message-body p:last-child {
      margin-bottom: 0;
    }

    .tool-chip {
      display: inline-flex;
      align-items: center;
      gap: 0.35rem;
      margin: 0.2rem 0;
      padding: 0.2rem 0.55rem;
      border-radius: 999px;
      border: 1px solid var(--border);
      background: var(--subtle-bg);
      color: var(--text-secondary);
      font-size: 0.72rem;
      font-family: var(--font-code);
    }
    .tool-chip::before {
      content: "▸";
      color: var(--accent);
      font-weight: 700;
    }

    .message.clawie {
      align-self: flex-start;
      background: rgba(255, 255, 255, 0.025);
      border: 1px solid var(--border);
      border-left: 3px solid var(--accent);
      color: var(--text-secondary);
      border-radius: 4px 12px 12px 12px;
      max-width: min(96%, 640px);
    }

    .message.user {
      align-self: flex-end;
      background: rgba(var(--accent-rgb), 0.16);
      border: 1px solid rgba(var(--accent-rgb), 0.28);
      color: var(--text-primary);
      border-radius: 12px 4px 12px 12px;
    }

    .message.user .message-label {
      color: rgba(var(--accent-rgb), 0.85);
    }

    .message.thinking .message-body {
      color: var(--text-muted);
    }

    .clarification-card {
      margin-top: 0.7rem;
      padding: 0.85rem;
      border: 1px solid rgba(var(--accent-rgb), 0.36);
      border-left: 3px solid var(--accent);
      border-radius: 5px 12px 12px 12px;
      background: linear-gradient(135deg, rgba(var(--accent-rgb), 0.1), rgba(255,255,255,0.025) 60%);
      box-shadow: 0 12px 32px rgba(0,0,0,0.2), inset 0 1px rgba(255,255,255,0.035);
    }
    .clarification-kicker {
      margin-bottom: 0.4rem;
      color: var(--accent);
      font-family: var(--font-code);
      font-size: 0.64rem;
      font-weight: 700;
      letter-spacing: 0.1em;
      text-transform: uppercase;
    }
    .clarification-question {
      color: var(--text-primary);
      font-size: 0.88rem;
      font-weight: 600;
      line-height: 1.45;
    }
    .clarification-options {
      display: grid;
      gap: 0.45rem;
      margin-top: 0.75rem;
    }
    .clarification-option {
      width: 100%;
      display: flex;
      align-items: center;
      gap: 0.55rem;
      padding: 0.62rem 0.72rem;
      border: 1px solid var(--border);
      border-radius: 8px;
      background: rgba(0,0,0,0.18);
      color: var(--text-secondary);
      font: inherit;
      text-align: left;
      cursor: pointer;
      transition: border-color 0.12s ease, background 0.12s ease, color 0.12s ease, transform 0.12s ease;
    }
    .clarification-option:hover,
    .clarification-option:focus-visible,
    .clarification-option.is-selected {
      outline: none;
      border-color: rgba(var(--accent-rgb), 0.72);
      background: rgba(var(--accent-rgb), 0.13);
      color: var(--text-primary);
      transform: translateX(2px);
    }
    .clarification-index {
      display: grid;
      place-items: center;
      width: 1.45rem;
      height: 1.45rem;
      flex: none;
      border: 1px solid rgba(var(--accent-rgb), 0.45);
      border-radius: 5px;
      color: var(--accent);
      font-family: var(--font-code);
      font-size: 0.65rem;
    }
    .clarification-custom {
      display: flex;
      gap: 0.45rem;
      margin-top: 0.55rem;
    }
    .clarification-custom input {
      min-width: 0;
      flex: 1;
      padding: 0.58rem 0.65rem;
      border: 1px solid var(--border);
      border-radius: 8px;
      background: var(--bg-input);
      color: var(--text-primary);
      font: inherit;
    }
    .clarification-custom input:focus {
      outline: none;
      border-color: rgba(var(--accent-rgb), 0.7);
      box-shadow: 0 0 0 3px var(--accent-soft);
    }
    .clarification-submit {
      padding: 0.58rem 0.72rem;
      border: 1px solid rgba(var(--accent-rgb), 0.48);
      border-radius: 8px;
      background: rgba(var(--accent-rgb), 0.16);
      color: var(--accent);
      cursor: pointer;
      font-weight: 700;
    }
    .clarification-hint {
      margin-top: 0.55rem;
      color: var(--text-muted);
      font-family: var(--font-code);
      font-size: 0.62rem;
    }
    .context-compact-card {
      margin-top: 0.7rem;
      padding: 0.75rem;
      border: 1px solid rgba(var(--accent-rgb), 0.42);
      border-radius: 9px;
      background: rgba(var(--accent-rgb), 0.09);
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 0.75rem;
    }
    .context-compact-copy strong {
      display: block;
      color: var(--text-primary);
      font-size: 0.78rem;
    }
    .context-compact-copy span {
      color: var(--text-muted);
      font-size: 0.68rem;
    }
    .context-compact-action {
      flex: none;
      padding: 0.52rem 0.68rem;
      border: 1px solid rgba(var(--accent-rgb), 0.55);
      border-radius: 7px;
      background: var(--accent);
      color: #111113;
      font-family: var(--font-code);
      font-size: 0.68rem;
      font-weight: 800;
      cursor: pointer;
    }
    .thinking-dots::after {
      content: "";
      animation: thinkingDots 1.2s steps(4, end) infinite;
    }
    @keyframes thinkingDots {
      0% { content: ""; }
      25% { content: "."; }
      50% { content: ".."; }
      75% { content: "..."; }
    }

    .error-action-panel {
      margin-top: 0.75rem;
      padding: 0.85rem;
      background: rgba(245, 158, 11, 0.1);
      border: 1px solid rgba(245, 158, 11, 0.22);
      border-radius: var(--radius-sm);
      display: flex;
      flex-direction: column;
      gap: 0.65rem;
    }

    .error-action-panel.error-action-critical {
      background: rgba(239, 68, 68, 0.08);
      border-color: rgba(239, 68, 68, 0.25);
    }

    .error-action-text {
      font-size: 0.85rem;
      line-height: 1.45;
      color: var(--text-secondary);
    }

    .error-action-btn {
      align-self: flex-start;
      background: var(--accent);
      color: #ffffff;
      border: none;
      padding: 0.45rem 0.8rem;
      border-radius: var(--radius-sm);
      cursor: pointer;
      font-size: 0.8rem;
      font-weight: 600;
      transition: background 0.2s;
    }

    .error-action-btn:hover {
      background: var(--accent-hover);
    }

    .chat-input-row {
      border-top: 1px solid var(--border);
      background: rgba(0, 0, 0, 0.18);
      padding: 0.75rem 0.85rem 0.9rem;
      display: flex;
      flex-direction: column;
      align-items: stretch;
      gap: 0.55rem;
    }

    .composer-shell {
      display: flex;
      align-items: flex-end;
      gap: 0.55rem;
      width: 100%;
      padding: 0.45rem 0.5rem 0.45rem 0.75rem;
      border: 1px solid var(--border);
      border-radius: 14px;
      background: var(--bg-input);
      box-shadow: 0 0 0 0 transparent;
      transition: border-color 0.15s ease, box-shadow 0.15s ease;
    }
    .composer-shell:focus-within {
      border-color: rgba(var(--accent-rgb), 0.65);
      box-shadow: 0 0 0 3px var(--accent-soft);
    }

    .composer-model-chip {
      flex: none;
      font-size: 0.68rem;
      font-weight: 600;
      color: var(--text-secondary);
      background: var(--subtle-bg);
      border: 1px solid var(--border);
      border-radius: 999px;
      padding: 0.28rem 0.55rem;
      max-width: 120px;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      font-family: var(--font-code);
    }

    .composer-hint {
      font-size: 0.65rem;
      color: var(--text-muted);
      padding: 0 0.15rem;
      display: flex;
      justify-content: space-between;
      align-items: center;
      flex-wrap: wrap;
      gap: 0.5rem;
    }

    .mascot-status-control {
      display: inline-flex;
      align-items: center;
      gap: 0.35rem;
      color: var(--text-muted);
      white-space: nowrap;
    }
    .mascot-status-control select {
      appearance: none;
      color: var(--text-secondary);
      background-color: var(--subtle-bg);
      border: 1px solid var(--border);
      border-radius: 999px;
      padding: 0.2rem 1.45rem 0.2rem 0.55rem;
      font: 600 0.65rem/1 var(--font-code);
      cursor: pointer;
      background-image: linear-gradient(45deg, transparent 50%, var(--text-muted) 50%), linear-gradient(135deg, var(--text-muted) 50%, transparent 50%);
      background-position: calc(100% - 0.7rem) 50%, calc(100% - 0.45rem) 50%;
      background-size: 0.25rem 0.25rem, 0.25rem 0.25rem;
      background-repeat: no-repeat;
    }
    .mascot-status-control select:focus-visible {
      outline: 2px solid var(--accent);
      outline-offset: 2px;
    }

    .chat-input-row textarea {
      background: transparent;
      border: none;
      border-radius: 0;
      color: var(--text-primary);
      padding: 0.45rem 0.25rem;
      font-family: var(--font-ui);
      font-size: 0.9rem;
      min-height: 40px;
      max-height: 150px;
      flex: 1;
      outline: none;
      resize: none;
      transition: none;
      box-shadow: none;
    }

    .chat-input-row textarea:focus {
      border-color: transparent;
      box-shadow: none;
    }

    .suggestion-chip {
      background: rgba(255,255,255,0.03);
      border: 1px solid var(--border);
      border-radius: 99px;
      color: var(--text-secondary);
      padding: 0.35rem 0.85rem;
      font-size: 0.7rem;
      cursor: pointer;
      white-space: nowrap;
      transition: all 0.15s ease;
      font-weight: 500;
      display: inline-flex;
      align-items: center;
      gap: 0.25rem;
    }

    .editor-tabs {
      display: flex;
      align-items: center;
      gap: 0.35rem;
      min-width: 0;
      flex: 1;
    }
    .editor-tab {
      display: inline-flex;
      align-items: center;
      gap: 0.4rem;
      max-width: 220px;
      padding: 0.28rem 0.65rem;
      border-radius: 8px;
      border: 1px solid var(--border);
      background: rgba(255,255,255,0.03);
      color: var(--text-secondary);
      font-family: var(--font-code);
      font-size: 0.78rem;
      min-width: 0;
    }
    .editor-tab .tab-name {
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }
    .editor-tab .tab-path {
      color: var(--text-muted);
      font-size: 0.68rem;
    }
    .editor-tab .dirty-dot {
      width: 7px;
      height: 7px;
      border-radius: 50%;
      background: var(--accent);
      flex: none;
      opacity: 0;
    }
    .editor-tab.dirty .dirty-dot {
      opacity: 1;
    }
    .editor-tab.empty {
      border-style: dashed;
      color: var(--text-muted);
    }

    .editor-empty-actions {
      display: flex;
      gap: 0.5rem;
      margin-top: 0.35rem;
    }
    .editor-empty-actions button {
      background: var(--subtle-bg);
      border: 1px solid var(--border);
      color: var(--text-secondary);
      border-radius: 999px;
      padding: 0.4rem 0.85rem;
      font-size: 0.75rem;
      cursor: pointer;
    }
    .editor-empty-actions button:hover {
      border-color: var(--accent);
      color: var(--text-primary);
    }

    .icon-btn-round {
      width: 34px;
      height: 34px;
      border-radius: 50%;
      background: var(--accent);
      color: white;
      border: none;
      display: grid;
      place-items: center;
      cursor: pointer;
      transition: all 0.15s ease;
      flex: none;
    }

    .icon-btn-round:hover {
      background: var(--accent-hover);
    }

    .icon-btn-round:disabled {
      opacity: 0.5;
      cursor: not-allowed;
    }
    .accent-btn {
      background: var(--accent);
      color: #ffffff;
      border: none;
      padding: 0.5rem 1rem;
      border-radius: var(--radius-md);
      font-weight: 600;
      font-size: 0.8rem;
      cursor: pointer;
      display: flex;
      align-items: center;
      justify-content: center;
      gap: 0.5rem;
      transition: all 0.15s ease;
      width: 100%;
    }
    .accent-btn:hover {
      background: var(--accent-hover);
      transform: translateY(-1px);
    }
    .accent-btn:active {
      transform: translateY(0);
    }

    .suggestion-chip:hover {
      background: var(--accent-soft) !important;
      border-color: var(--accent) !important;
      color: var(--text-primary) !important;
      transform: translateY(-1px);
    }
    .suggestions-row::-webkit-scrollbar {
      display: none;
    }

    #editor-line-numbers::-webkit-scrollbar {
      display: none;
    }
    #editor-line-numbers {
      -ms-overflow-style: none;
      scrollbar-width: none;
    }

    #editor-textarea::-webkit-scrollbar {
      width: 6px;
      height: 6px;
    }
    #editor-textarea::-webkit-scrollbar-thumb {
      background: var(--border);
      border-radius: 3px;
    }
    #editor-textarea::-webkit-scrollbar-track {
      background: transparent;
    }

    @keyframes pulse-mic {
      0% { box-shadow: 0 0 0 0 rgba(239, 68, 68, 0.4); }
      70% { box-shadow: 0 0 0 8px rgba(239, 68, 68, 0); }
      100% { box-shadow: 0 0 0 0 rgba(239, 68, 68, 0); }
    }
    .listening-active {
      background: #ef4444 !important;
      color: white !important;
      border-color: #ef4444 !important;
      animation: pulse-mic 1.5s infinite;
    }

    /* Modal Styles */
    .modal-overlay {
      position: fixed;
      top: 0;
      left: 0;
      width: 100vw;
      height: 100vh;
      background: var(--modal-backdrop);
      backdrop-filter: blur(4px);
      display: grid;
      place-items: center;
      z-index: 1000;
      opacity: 1;
      transition: opacity 0.2s ease;
    }
    .modal-overlay[hidden] {
      display: none;
      opacity: 0;
      pointer-events: none;
    }
    .modal-content {
      background: var(--bg-card);
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      width: min(400px, 90%);
      box-shadow: var(--modal-shadow);
      overflow: hidden;
      animation: modalFadeIn 0.2s ease;
    }
    #settings-modal .modal-content {
      width: min(720px, calc(100vw - 32px));
      height: min(720px, calc(100vh - 32px));
      display: grid;
      grid-template-rows: auto auto 1fr auto;
      background: rgba(18, 18, 24, 0.75);
      backdrop-filter: blur(16px);
      -webkit-backdrop-filter: blur(16px);
      border: 1px solid rgba(255, 255, 255, 0.08);
      box-shadow: 0 20px 50px rgba(0, 0, 0, 0.4);
    }
    #instance-log-modal .modal-content {
      width: min(760px, calc(100vw - 32px));
      height: min(640px, calc(100vh - 32px));
      display: grid;
      grid-template-rows: auto 1fr;
    }
    .log-body {
      padding: 1rem;
      overflow: auto;
      background: #050507;
      font-family: var(--font-code);
      color: #d4d4d8;
    }
    .log-line {
      border-left: 3px solid #303044;
      padding: 0.45rem 0.65rem;
      margin-bottom: 0.5rem;
      background: rgba(255,255,255,0.035);
      overflow-wrap: anywhere;
    }
    .log-line strong {
      color: #86efac;
    }
    @keyframes modalFadeIn {
      from { transform: scale(0.95); opacity: 0; }
      to { transform: scale(1); opacity: 1; }
    }
    .modal-header {
      padding: 1.25rem 1.5rem;
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
    }
    .modal-header h3 {
      font-size: 1rem;
      font-weight: 600;
      color: var(--text-primary);
    }
    .close-btn {
      background: transparent;
      border: none;
      color: var(--text-muted);
      font-size: 1.5rem;
      cursor: pointer;
      line-height: 1;
      transition: color 0.15s ease;
    }
    .close-btn:hover {
      color: var(--text-primary);
    }
    .modal-body {
      padding: 1.5rem;
      display: flex;
      flex-direction: column;
      gap: 1.25rem;
    }
    #settings-modal .modal-body {
      padding: 0;
      overflow: hidden;
      display: block;
    }
    .settings-tabs {
      display: flex;
      gap: clamp(0.85rem, 3vw, 1.5rem);
      border-bottom: 1px solid var(--border);
      padding: 0 1.5rem;
      background: rgba(255, 255, 255, 0.01);
      overflow-x: auto;
      scrollbar-width: none;
    }
    .settings-tabs::-webkit-scrollbar { display: none; }
    .settings-tab-btn {
      background: transparent;
      border: none;
      color: var(--text-muted);
      padding: 1rem 0;
      font-size: 0.85rem;
      font-weight: 600;
      cursor: pointer;
      position: relative;
      white-space: nowrap;
      transition: color 0.2s ease;
    }
    .settings-tab-btn:hover {
      color: var(--text-primary);
    }
    .settings-tab-btn.active {
      color: var(--accent);
    }
    .settings-tab-btn.active::after {
      content: '';
      position: absolute;
      bottom: 0;
      left: 0;
      width: 100%;
      height: 2px;
      background: var(--accent);
      border-radius: 2px;
    }
    .settings-tab-content {
      display: none;
      height: 100%;
      overflow-y: auto;
      padding: 1.5rem;
    }
    .settings-tab-content.active {
      display: block;
    }
    .settings-pane-grid {
      display: grid;
      grid-template-columns: repeat(2, minmax(0, 1fr));
      gap: 1rem;
      align-content: start;
    }
    .password-input-wrapper {
      position: relative;
      display: flex;
      align-items: center;
      width: 100%;
    }
    .password-input-wrapper input {
      width: 100%;
      padding-right: 2.25rem !important;
    }
    .password-toggle-btn {
      position: absolute;
      right: 0.75rem;
      background: transparent;
      border: none;
      color: var(--text-muted);
      cursor: pointer;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 0;
      transition: color 0.15s ease;
    }
    .password-toggle-btn:hover {
      color: var(--text-primary);
    }
    .password-toggle-btn svg {
      width: 16px;
      height: 16px;
    }
    .settings-connection-status {
      display: flex;
      align-items: center;
      gap: 0.5rem;
      font-size: 0.75rem;
      margin-top: 0.25rem;
    }
    .status-dot {
      width: 8px;
      height: 8px;
      border-radius: 50%;
      background: var(--text-muted);
      display: inline-block;
    }
    .status-dot.success {
      background: #10b981;
      box-shadow: 0 0 8px rgba(16, 185, 129, 0.5);
    }
    .status-dot.error {
      background: #ef4444;
      box-shadow: 0 0 8px rgba(239, 68, 68, 0.5);
    }
    .status-dot.testing {
      background: #3b82f6;
      box-shadow: 0 0 8px rgba(59, 130, 246, 0.5);
      animation: pulse-status 1s infinite alternate;
    }
    @keyframes pulse-status {
      from { opacity: 0.5; }
      to { opacity: 1; }
    }
    .settings-group {
      display: flex;
      flex-direction: column;
      gap: 0.5rem;
    }
    #settings-modal .settings-group {
      background: var(--subtle-bg);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      padding: 1rem;
      min-width: 0;
    }
    #settings-modal .settings-group.settings-wide {
      grid-column: 1 / -1;
    }
    .settings-group label {
      font-size: 0.75rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.05em;
      color: var(--text-muted);
    }
    .settings-group select {
      width: 100%;
    }
    .settings-help {
      font-size: 0.72rem;
      color: var(--text-muted);
      line-height: 1.45;
    }
    .provider-catalog-tools {
      display: grid;
      grid-template-columns: minmax(0, 1fr) auto;
      gap: 0.55rem;
      align-items: center;
    }
    .provider-catalog-tools input {
      min-width: 0;
    }
    .provider-model-status {
      min-height: 1rem;
      color: var(--text-muted);
      font-size: 0.72rem;
      line-height: 1.4;
    }
    .provider-model-status.success { color: #86efac; }
    .provider-model-status.error { color: #fca5a5; }
    .provider-key-row[hidden] { display: none; }
    .developer-connections {
      display: grid;
      gap: 0.75rem;
    }
    .developer-connection-row {
      display: grid;
      grid-template-columns: 2.25rem minmax(0, 1fr) auto;
      gap: 0.85rem;
      align-items: center;
      padding: 0.9rem;
      background: color-mix(in srgb, var(--bg-card) 72%, transparent);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
    }
    .developer-connection-mark {
      width: 2.25rem;
      height: 2.25rem;
      display: grid;
      place-items: center;
      border-radius: 0.7rem;
      color: var(--accent);
      background: rgba(var(--accent-rgb), 0.1);
      border: 1px solid rgba(var(--accent-rgb), 0.25);
      font: 800 0.72rem/1 var(--font-code, monospace);
    }
    .developer-connection-mark svg {
      width: 1.25rem;
      height: 1.25rem;
      display: block;
      fill: currentColor;
    }
    .developer-connection-mark.vercel-mark svg {
      fill: none;
      stroke: currentColor;
      stroke-width: 1.8;
      stroke-linejoin: round;
    }
    .developer-connection-copy {
      min-width: 0;
    }
    .developer-connection-heading {
      display: flex;
      align-items: center;
      gap: 0.5rem;
      margin-bottom: 0.22rem;
      color: var(--text-primary);
      font-size: 0.86rem;
      font-weight: 700;
    }
    .developer-connection-detail {
      color: var(--text-muted);
      font-size: 0.72rem;
      line-height: 1.45;
      overflow-wrap: anywhere;
    }
    .developer-connection-actions {
      display: flex;
      gap: 0.45rem;
      flex-wrap: wrap;
      justify-content: flex-end;
    }
    .developer-connection-actions button {
      white-space: nowrap;
    }
    .developer-workspace {
      display: flex;
      align-items: center;
      gap: 0.5rem;
      color: var(--text-muted);
      font: 0.7rem/1.45 var(--font-code, monospace);
      overflow-wrap: anywhere;
    }
    .developer-connection-log {
      min-height: 5.5rem;
      max-height: 13rem;
      margin: 0;
      padding: 0.85rem;
      overflow: auto;
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      background: #0b0b0d;
      color: #d7d7db;
      font: 0.72rem/1.55 var(--font-code, monospace);
      white-space: pre-wrap;
      overflow-wrap: anywhere;
    }
    @media (max-width: 760px) {
      .developer-connection-row {
        grid-template-columns: 2.25rem minmax(0, 1fr);
      }
      .developer-connection-actions {
        grid-column: 1 / -1;
        justify-content: flex-start;
      }
    }
    .theme-options {
      display: flex;
      gap: 0.75rem;
      padding-top: 0.25rem;
    }
    .theme-opt {
      width: 32px;
      height: 32px;
      border-radius: 50%;
      border: 2px solid transparent;
      cursor: pointer;
      position: relative;
      transition: transform 0.15s ease, border-color 0.15s ease;
    }
    .theme-opt:hover {
      transform: scale(1.1);
    }
    .theme-opt.active {
      border-color: var(--text-primary);
      transform: scale(1.1);
    }
    .theme-opt.orange { background: #f97316; }
    .theme-opt.blue { background: #2563eb; }
    .theme-opt.purple { background: #8b5cf6; }
    .theme-opt.green { background: #10b981; }
    
    .modal-footer {
      padding: 1rem 1.5rem;
      border-top: 1px solid var(--border);
      background: var(--panel-overlay);
      display: flex;
      justify-content: flex-end;
    }
    .settings-btn-save {
      background: var(--accent);
      color: #ffffff;
      border: none;
      padding: 0.5rem 1rem;
      border-radius: var(--radius-md);
      font-weight: 600;
      font-size: 0.8rem;
      cursor: pointer;
      transition: background 0.15s ease;
    }
    .settings-btn-save:hover {
      background: var(--accent-hover);
    }
    .settings-btn-secondary {
      background: var(--bg-input);
      color: var(--text-primary);
      border: 1px solid var(--border);
      padding: 0.5rem 1rem;
      border-radius: var(--radius-md);
      font-weight: 600;
      font-size: 0.8rem;
      cursor: pointer;
      transition: border-color 0.15s ease, background 0.15s ease;
    }
    .settings-btn-secondary:hover {
      background: var(--hover-bg);
      border-color: var(--border-hover);
    }
    @media (max-width: 680px) {
      #settings-modal .modal-content {
        width: calc(100vw - 24px);
        height: calc(100vh - 24px);
      }
      #settings-modal .modal-body {
        grid-template-columns: 1fr;
      }
      .provider-catalog-tools {
        grid-template-columns: 1fr;
      }
    }

    /* CURATED DESIGNER THEMES */
    :root[data-app-theme="tokyo-night"] {
      color-scheme: dark;
      --bg-main: #1a1b26;
      --bg-sidebar: #16161e;
      --bg-card: #24283b;
      --bg-input: #16161e;
      --bg-code: #16161f;
      --header-bg: rgba(26, 27, 38, 0.88);
      --panel-overlay: rgba(0, 0, 0, 0.2);
      --subtle-bg: rgba(255, 255, 255, 0.02);
      --hover-bg: rgba(255, 255, 255, 0.04);
      --inline-code-bg: rgba(255, 255, 255, 0.06);
      --modal-backdrop: rgba(0, 0, 0, 0.65);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.3);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.55);
      --editor-text: #a9b1d6;
      --border: #383e5a;
      --border-hover: #414868;
      --text-primary: #c0caf5;
      --text-secondary: #a9b1d6;
      --text-muted: #565f89;
      --text-disabled: #444b6a;
    }

    :root[data-app-theme="dracula"] {
      color-scheme: dark;
      --bg-main: #282a36;
      --bg-sidebar: #21222c;
      --bg-card: #2d313f;
      --bg-input: #1e1f29;
      --bg-code: #1e1f29;
      --header-bg: rgba(33, 34, 44, 0.88);
      --panel-overlay: rgba(0, 0, 0, 0.2);
      --subtle-bg: rgba(255, 255, 255, 0.02);
      --hover-bg: rgba(255, 255, 255, 0.04);
      --inline-code-bg: rgba(255, 255, 255, 0.06);
      --modal-backdrop: rgba(0, 0, 0, 0.65);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.3);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.55);
      --editor-text: #f8f8f2;
      --border: #44475a;
      --border-hover: #6272a4;
      --text-primary: #f8f8f2;
      --text-secondary: #e2e2dc;
      --text-muted: #6272a4;
      --text-disabled: #44475a;
    }

    :root[data-app-theme="nord"] {
      color-scheme: dark;
      --bg-main: #2e3440;
      --bg-sidebar: #242933;
      --bg-card: #3b4252;
      --bg-input: #242933;
      --bg-code: #20242c;
      --header-bg: rgba(36, 41, 51, 0.88);
      --panel-overlay: rgba(0, 0, 0, 0.2);
      --subtle-bg: rgba(255, 255, 255, 0.02);
      --hover-bg: rgba(255, 255, 255, 0.04);
      --inline-code-bg: rgba(255, 255, 255, 0.06);
      --modal-backdrop: rgba(0, 0, 0, 0.65);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.3);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.55);
      --editor-text: #eceff4;
      --border: #4c566a;
      --border-hover: #81a1c1;
      --text-primary: #eceff4;
      --text-secondary: #e5e9f0;
      --text-muted: #8892b0;
      --text-disabled: #4c566a;
    }

    :root[data-app-theme="synthwave"] {
      color-scheme: dark;
      --bg-main: #2b213a;
      --bg-sidebar: #241b2f;
      --bg-card: #34294f;
      --bg-input: #241b2f;
      --bg-code: #1c1424;
      --header-bg: rgba(36, 27, 47, 0.88);
      --panel-overlay: rgba(0, 0, 0, 0.2);
      --subtle-bg: rgba(255, 255, 255, 0.02);
      --hover-bg: rgba(255, 255, 255, 0.04);
      --inline-code-bg: rgba(255, 255, 255, 0.06);
      --modal-backdrop: rgba(0, 0, 0, 0.65);
      --panel-shadow: 0 12px 30px rgba(0, 0, 0, 0.3);
      --modal-shadow: 0 20px 40px rgba(0, 0, 0, 0.55);
      --editor-text: #fede5d;
      --border: #523c75;
      --border-hover: #f92aad;
      --text-primary: #f0efe2;
      --text-secondary: #b3a7d4;
      --text-muted: #8473a5;
      --text-disabled: #523c75;
    }

    /* CUSTOM DYNAMIC FONTS */
    :root[data-font-ui="inter"] {
      --font-ui: "Inter", system-ui, -apple-system, sans-serif;
    }
    :root[data-font-ui="outfit"] {
      --font-ui: "Outfit", system-ui, -apple-system, sans-serif;
    }
    :root[data-font-ui="fira-sans"] {
      --font-ui: "Fira Sans", system-ui, -apple-system, sans-serif;
    }
    :root[data-font-ui="system"] {
      --font-ui: system-ui, -apple-system, sans-serif;
    }

    :root[data-font-code="jetbrains"] {
      --font-code: "JetBrains Mono", ui-monospace, monospace;
    }
    :root[data-font-code="fira-code"] {
      --font-code: "Fira Code", ui-monospace, monospace;
    }
    :root[data-font-code="source-code"] {
      --font-code: "Source Code Pro", ui-monospace, monospace;
    }
    :root[data-font-code="monospace"] {
      --font-code: ui-monospace, monospace;
    }

    /* COMPACT DENSITY SETTINGS */
    :root[data-layout-density="compact"] {
      --radius-lg: 6px;
      --radius-md: 4px;
      --radius-sm: 3px;
    }
    :root[data-layout-density="compact"] body {
      font-size: 13px;
    }
    :root[data-layout-density="compact"] .sidebar {
      width: 220px;
    }
    :root[data-layout-density="compact"] .file {
      padding: 0.35rem 0.5rem !important;
      font-size: 0.75rem;
    }
    :root[data-layout-density="compact"] .message {
      padding: 0.5rem 0.75rem !important;
    }
    :root[data-layout-density="compact"] .message-content {
      font-size: 0.82rem;
    }
    :root[data-layout-density="compact"] header {
      padding: 0.5rem 1rem !important;
      height: 48px;
    }
    :root[data-layout-density="compact"] .editor-header {
      padding: 0.35rem 0.75rem !important;
    }

    /* SLIM SIDEBAR SETTINGS */
    :root[data-sidebar-layout="slim"] .sidebar {
      width: 68px !important;
      padding: 1.25rem 0.5rem !important;
      align-items: center;
    }
    :root[data-sidebar-layout="slim"] .sidebar-title h2,
    :root[data-sidebar-layout="slim"] #current-folder span,
    :root[data-sidebar-layout="slim"] .file span {
      display: none !important;
    }
    :root[data-sidebar-layout="slim"] #current-folder {
      justify-content: center;
      padding: 0.5rem 0 !important;
    }
    :root[data-sidebar-layout="slim"] .file {
      justify-content: center !important;
      padding: 0.5rem 0 !important;
    }
    :root[data-sidebar-layout="slim"] .file svg {
      width: 18px !important;
      height: 18px !important;
    }

    /* AMBIENT GLOW ANIMATION */
    .ambient-glow {
      position: fixed;
      width: 500px;
      height: 500px;
      border-radius: 50%;
      background: radial-gradient(circle, rgba(var(--accent-rgb), 0.08) 0%, rgba(var(--accent-rgb), 0) 70%);
      filter: blur(80px);
      z-index: -1;
      pointer-events: none;
      opacity: 0;
      transition: opacity 0.5s ease;
    }
    :root[data-ambient-glow="true"] .ambient-glow {
      opacity: 1;
    }
    #ambient-glow-1 {
      top: -150px;
      left: -150px;
      animation: float-glow-1 25s infinite alternate ease-in-out;
    }
    #ambient-glow-2 {
      bottom: -200px;
      right: -150px;
      animation: float-glow-2 30s infinite alternate ease-in-out;
    }
    #ambient-glow-3 {
      top: 40%;
      left: 50%;
      transform: translate(-50%, -50%);
      width: 700px;
      height: 700px;
      background: radial-gradient(circle, rgba(var(--accent-rgb), 0.03) 0%, rgba(var(--accent-rgb), 0) 75%);
    }
    @keyframes float-glow-1 {
      0% { transform: translate(0, 0) scale(1); }
      100% { transform: translate(150px, 100px) scale(1.15); }
    }
    @keyframes float-glow-2 {
      0% { transform: translate(0, 0) scale(1); }
      100% { transform: translate(-120px, -100px) scale(0.9); }
    }

    /* RETRO CRT TERMINAL SCANLINES & GLOW */
    :root[data-terminal-glow="true"] .log-body {
      position: relative;
      text-shadow: 0 0 4px rgba(134, 239, 172, 0.45);
    }
    :root[data-terminal-glow="true"] .log-body::after {
      content: "";
      position: absolute;
      top: 0; left: 0; bottom: 0; right: 0;
      background: linear-gradient(rgba(18, 16, 16, 0) 50%, rgba(0, 0, 0, 0.18) 50%);
      background-size: 100% 4px;
      pointer-events: none;
      z-index: 10;
    }

    /* PULSATING STATUS AURA */
    :root[data-status-pulsate="true"] #status.busy,
    :root[data-status-pulsate="true"] #status.thinking {
      animation: pulse-status-aura 1.5s infinite alternate ease-in-out;
      box-shadow: 0 0 12px rgba(var(--accent-rgb), 0.5);
    }
    @keyframes pulse-status-aura {
      0% { box-shadow: 0 0 4px rgba(var(--accent-rgb), 0.3); }
      100% { box-shadow: 0 0 16px rgba(var(--accent-rgb), 0.7); }
    }
    @keyframes float-shrimp {
      0% { transform: translateY(0) rotate(0deg); }
      50% { transform: translateY(-15px) rotate(10deg); }
      100% { transform: translateY(0) rotate(0deg); }
    }

    /* AUTOMATION FLOW BUILDER STYLE */
    .automations-page {
      display: block;
      padding: 1.5rem;
      height: calc(100vh - 64px);
      overflow: hidden;
    }
    .automation-builder-container {
      display: grid;
      grid-template-columns: 1fr 340px;
      gap: 1.5rem;
      height: 100%;
      align-items: start;
    }
    .automation-canvas {
      background: var(--bg-card);
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      height: 100%;
      display: grid;
      grid-template-rows: auto 1fr;
      overflow: hidden;
      box-shadow: var(--panel-shadow);
    }
    .canvas-header {
      padding: 1.25rem 1.5rem;
      border-bottom: 1px solid var(--border);
      display: flex;
      justify-content: space-between;
      align-items: center;
      background: rgba(255,255,255,0.01);
    }
    .canvas-header h3 {
      font-size: 0.95rem;
      font-weight: 600;
      color: var(--text-primary);
      margin: 0;
    }
    .canvas-subtitle {
      font-size: 0.72rem;
      color: var(--text-muted);
    }
    .canvas-actions {
      display: flex;
      gap: 0.5rem;
    }
    .flow-nodes-list {
      padding: 2rem;
      overflow-y: auto;
      display: flex;
      flex-direction: column;
      align-items: center;
      gap: 0;
    }
    .flow-node {
      background: var(--bg-main);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      width: 260px;
      box-shadow: 0 4px 20px rgba(0, 0, 0, 0.15);
      overflow: hidden;
      transition: border-color 0.2s ease, box-shadow 0.2s ease;
      animation: node-fade-in 0.25s ease-out;
      cursor: grab;
      position: absolute;
    }
    .flow-node:active {
      cursor: grabbing;
    }
    @keyframes node-fade-in {
      from { opacity: 0; transform: translateY(10px); }
      to { opacity: 1; transform: translateY(0); }
    }
    .flow-node:hover {
      border-color: var(--border-hover);
      box-shadow: 0 6px 24px rgba(0, 0, 0, 0.25);
    }
    .flow-node.trigger-node {
      border-left: 4px solid var(--accent);
    }
    .flow-node.action-node {
      border-left: 4px solid #3b82f6;
    }
    .flow-node input,
    .flow-node textarea,
    .flow-node select {
      font-size: 0.7rem;
      padding: 0.3rem 0.5rem;
    }
    .node-port {
      width: 10px;
      height: 10px;
      background: var(--border);
      border: 2px solid var(--bg-card);
      border-radius: 50%;
      position: absolute;
      z-index: 10;
      transition: background-color 0.2s, transform 0.2s;
    }
    .node-port:hover {
      background: var(--accent) !important;
      transform: translateY(-50%) scale(1.3);
    }
    .input-port {
      left: -6px;
      top: 35px; /* middle of header */
      transform: translateY(-50%);
    }
    .output-port {
      right: -6px;
      top: 35px; /* middle of header */
      transform: translateY(-50%);
    }
    @keyframes stroke-pulse {
      to {
        stroke-dashoffset: -20;
      }
    }
    .connection-path.simulating {
      stroke: #10b981 !important;
      stroke-dasharray: 6, 4;
      animation: stroke-pulse 1s infinite linear;
    }
    .drawer-field-wrap {
      display: flex;
      flex-direction: column;
      gap: 0.35rem;
      margin-bottom: 0.5rem;
    }
    .drawer-field-wrap label {
      font-size: 0.75rem;
      color: var(--text-muted);
      font-weight: 500;
    }
    .drawer-field-wrap input,
    .drawer-field-wrap textarea,
    .drawer-field-wrap select {
      background: var(--bg-main);
      border: 1px solid var(--border);
      border-radius: var(--radius-sm);
      color: var(--text-primary);
      padding: 0.5rem;
      font-size: 0.8rem;
    }
    .flow-node.action-node.ai-agent-node {
      border-left-color: #3b82f6;
    }
    .flow-node.action-node.simple-agent-node {
      border-left-color: #8b5cf6;
    }
    .flow-node.action-node.email-node {
      border-left-color: #ea580c;
    }
    .flow-node.action-node.summarize-node {
      border-left-color: #06b6d4;
    }
    .flow-node.action-node.slack-node {
      border-left-color: #ec4899;
    }
    .flow-node.action-node.bash-node {
      border-left-color: #10b981;
    }
    .flow-node.action-node.notify-node {
      border-left-color: #f59e0b;
    }
    .flow-node.action-node.http-node {
      border-left-color: #38bdf8;
    }
    .flow-node.action-node.nested-node {
      border-left-color: #fb7185;
    }
    .flow-node.action-node.routing-node {
      border-left-color: #fbbf24;
    }
    .flow-node.action-node.iterator-node {
      border-left-color: #34d399;
    }
    .node-header {
      padding: 0.75rem 1rem;
      background: rgba(255, 255, 255, 0.02);
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      gap: 0.75rem;
    }
    .node-icon {
      width: 28px;
      height: 28px;
      border-radius: var(--radius-sm);
      background: rgba(var(--accent-rgb), 0.1);
      color: var(--accent);
      display: grid;
      place-items: center;
      font-size: 0.95rem;
    }
    .node-title-wrap {
      display: flex;
      flex-direction: column;
      flex: 1;
      min-width: 0;
    }
    .node-label {
      font-size: 0.6rem;
      font-weight: 700;
      color: var(--accent);
      letter-spacing: 0.05em;
    }
    .node-name {
      font-size: 0.82rem;
      color: var(--text-primary);
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }
    .node-remove-btn {
      background: transparent;
      border: none;
      color: var(--text-muted);
      font-size: 1.2rem;
      cursor: pointer;
      line-height: 1;
      padding: 0 0.25rem;
      transition: color 0.15s ease;
    }
    .node-remove-btn:hover {
      color: #ef4444;
    }
    .node-body {
      padding: 1rem;
      display: flex;
      flex-direction: column;
      gap: 0.5rem;
    }
    .node-body label {
      font-size: 0.68rem;
      font-weight: 600;
      color: var(--text-muted);
      text-transform: uppercase;
      letter-spacing: 0.02em;
    }
    .node-body input, .node-body textarea {
      width: 100%;
      font-size: 0.78rem;
      background: var(--bg-input);
      border: 1px solid var(--border);
      border-radius: var(--radius-sm);
      padding: 0.4rem 0.65rem;
      color: var(--text-primary);
      outline: none;
      transition: border-color 0.15s ease;
    }
    .node-body input:focus, .node-body textarea:focus {
      border-color: var(--accent);
    }
    
    /* FLOW CONNECTOR ELEMENTS */
    .flow-connector {
      display: flex;
      flex-direction: column;
      align-items: center;
      height: 64px;
      position: relative;
    }
    .connector-line {
      width: 2px;
      height: 100%;
      background: var(--border);
    }
    .add-node-btn {
      position: absolute;
      top: 50%;
      transform: translateY(-50%);
      width: 24px;
      height: 24px;
      border-radius: 50%;
      background: var(--bg-card);
      border: 1px solid var(--border);
      color: var(--text-secondary);
      display: grid;
      place-items: center;
      cursor: pointer;
      font-size: 0.95rem;
      font-weight: bold;
      transition: all 0.15s ease;
      box-shadow: 0 2px 8px rgba(0, 0, 0, 0.1);
    }
    .add-node-btn:hover {
      border-color: var(--accent);
      color: var(--accent);
      transform: translateY(-50%) scale(1.15);
    }

    /* RIGHT SIDEBAR: TOOLBOX */
    .automation-toolbox {
      background: var(--bg-card);
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      padding: 1.5rem;
      height: 100%;
      overflow-y: auto;
      box-shadow: var(--panel-shadow);
      display: flex;
      flex-direction: column;
      gap: 1.25rem;
    }
    .automation-toolbox h3 {
      font-size: 0.95rem;
      font-weight: 600;
      color: var(--text-primary);
      margin: 0;
    }
    .toolbox-desc {
      font-size: 0.72rem;
      color: var(--text-muted);
      margin: 0;
      line-height: 1.4;
    }
    .toolbox-section h4 {
      font-size: 0.72rem;
      font-weight: 700;
      text-transform: uppercase;
      letter-spacing: 0.05em;
      color: var(--text-muted);
      margin: 0 0 0.75rem 0;
    }
    .template-presets-grid {
      display: grid;
      grid-template-columns: 1fr;
      gap: 0.5rem;
    }
    .template-chip {
      background: var(--bg-main);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      padding: 0.65rem 0.85rem;
      text-align: left;
      cursor: pointer;
      transition: all 0.2s ease;
      display: flex;
      flex-direction: column;
      gap: 0.15rem;
      width: 100%;
    }
    .template-chip:hover {
      border-color: var(--accent);
      transform: translateX(2px);
      background: rgba(var(--accent-rgb), 0.02);
    }
    .template-chip strong {
      font-size: 0.78rem;
      color: var(--text-primary);
    }
    .template-chip span {
      font-size: 0.68rem;
      color: var(--text-muted);
    }
    .tools-grid {
      display: flex;
      flex-direction: column;
      gap: 0.5rem;
    }
    .tool-item {
      background: var(--bg-main);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      padding: 0.65rem;
      display: flex;
      align-items: center;
      gap: 0.75rem;
      cursor: pointer;
      transition: all 0.15s ease;
    }
    .tool-item:hover {
      border-color: var(--border-hover);
      transform: scale(1.02);
    }
    .tool-icon {
      font-size: 1.15rem;
      width: 32px;
      height: 32px;
      border-radius: var(--radius-sm);
      background: rgba(255, 255, 255, 0.02);
      display: grid;
      place-items: center;
    }
    .tool-item strong {
      font-size: 0.78rem;
      color: var(--text-primary);
      display: block;
    }
    .tool-item span {
      font-size: 0.65rem;
      color: var(--text-muted);
      display: block;
    }

    /* Reference-led code landing: one calm canvas that becomes the editor on demand. */
    :root {
      --accent-rgb: 243, 105, 78;
      --accent-hover: #ff7a5e;
      --bg-main: #121212;
      --bg-sidebar: #0f0f10;
      --bg-card: #1b1b1c;
      --bg-input: #1b1b1c;
      --bg-code: #101011;
      --border: #2b2b2d;
      --border-hover: #444447;
      --text-primary: #f1f0ee;
      --text-secondary: #c6c3bf;
      --text-muted: #817e7a;
    }

    .ambient-glow { display: none !important; }

    .sidebar {
      width: 304px;
      padding: 1rem 0.85rem 0.85rem;
      gap: 0.8rem;
    }

    #file-sidebar-content { gap: 0.75rem; }

    .sidebar-search {
      height: 40px;
      display: flex;
      align-items: center;
      gap: 0.65rem;
      padding: 0 0.8rem;
      border: 1px solid var(--border);
      border-radius: 10px;
      background: #19191a;
      color: var(--text-muted);
    }

    .sidebar-search input {
      min-width: 0;
      width: 100%;
      border: 0;
      padding: 0;
      background: transparent;
      box-shadow: none;
      font-size: 0.86rem;
    }

    .sidebar-search input:focus { box-shadow: none; }

    .sidebar-new-action {
      height: 40px;
      width: 100%;
      display: flex;
      align-items: center;
      gap: 0.7rem;
      padding: 0 0.85rem;
      border: 1px solid #424244;
      border-radius: 9px;
      background: #333334;
      color: #f4f3f1;
      font: 500 0.87rem var(--font-ui);
      cursor: pointer;
    }

    .sidebar-new-action:hover { background: #3b3b3c; }

    .sidebar-title { padding: 0.25rem 0.45rem 0; }
    .sidebar-title h2 {
      font-size: 0.78rem;
      letter-spacing: 0;
      text-transform: none;
      color: var(--text-secondary);
    }

    #current-folder {
      border: 0;
      background: transparent;
      padding: 0.25rem 0.45rem;
      color: var(--text-muted);
    }

    .file {
      border-left-width: 2px;
      border-radius: 7px;
      padding: 0.48rem 0.55rem;
      font-family: var(--font-ui);
      font-size: 0.79rem;
    }

    .workspace {
      background: var(--bg-main);
    }

    .workspace > header {
      height: 58px;
      padding: 0 1.35rem;
      border-bottom-color: #242426;
      background: rgba(18, 18, 18, 0.94);
    }

    .top-brand { letter-spacing: 0.04em; }
    .plan-pill { display: none; }
    .view-switch { margin-left: auto; }
    .view-tab.active { background: #363638; }

    main { padding: 0; align-items: stretch; }
    .code-context-strip { display: none !important; }

    .workspace-content-wrap {
      max-width: none;
      padding: 0;
      gap: 0;
    }

    .workspace-content-wrap:not(.has-open-file) .chat-panel {
      width: 100%;
      max-width: none;
      min-width: 0;
      flex: 1;
      border: 0;
      border-radius: 0;
      background: transparent;
      box-shadow: none;
    }

    .workspace-content-wrap:not(.has-open-file) .chat-header,
    .workspace-content-wrap:not(.has-open-file) .editor-panel,
    .workspace-content-wrap:not(.has-open-file) .code-split-handle {
      display: none !important;
    }

    .workspace-content-wrap:not(.has-open-file) .chat-messages {
      width: min(100%, 860px);
      margin: 0 auto;
      padding: clamp(2rem, 6vh, 4.5rem) 1.5rem 1.5rem;
      background: transparent;
    }

    .workspace-content-wrap:not(.has-open-file).engaged .chat-messages {
      padding-top: 1.5rem;
    }

    .workspace-content-wrap:not(.has-open-file) .chat-input-row {
      width: min(calc(100% - 3rem), 860px);
      margin: 0 auto;
      padding: 0.65rem 0 1.2rem;
      border: 0;
      background: transparent;
    }

    .code-home {
      width: 100%;
      display: flex;
      flex-direction: column;
      gap: clamp(2rem, 5vh, 3.8rem);
    }

    .workspace-content-wrap.engaged .code-home,
    .workspace-content-wrap.has-open-file .code-home { display: none; }

    .code-home-greeting {
      display: flex;
      align-items: center;
      gap: 0.8rem;
    }

    .code-home-mark {
      width: 24px;
      height: 24px;
      display: grid;
      place-items: center;
      color: var(--accent);
      font-size: 1.3rem;
      filter: drop-shadow(0 0 10px rgba(var(--accent-rgb), 0.26));
    }

    .code-home h1 {
      font-size: clamp(1.55rem, 2.3vw, 2rem);
      font-weight: 450;
      letter-spacing: -0.035em;
      color: var(--text-primary);
    }

    .website-reader-card {
      display: grid;
      gap: 0.65rem;
      margin-top: 1rem;
      padding: 0.9rem 1rem;
      border: 1px solid color-mix(in srgb, var(--accent) 28%, var(--border));
      border-radius: var(--radius-md);
      background: linear-gradient(120deg, rgba(var(--accent-rgb), 0.09), rgba(255,255,255,0.02));
    }
    .website-reader-head { display: flex; align-items: center; gap: 0.55rem; }
    .website-reader-head svg { color: var(--accent); flex: none; }
    .website-reader-head strong { color: var(--text-primary); font-size: 0.82rem; }
    .website-reader-card p { margin: 0; color: var(--text-muted); font-size: 0.72rem; line-height: 1.45; }
    .website-reader-form { display: flex; gap: 0.5rem; }
    .website-reader-form input { min-width: 0; flex: 1; }
    .website-reader-form button { flex: none; }
    @media (max-width: 620px) { .website-reader-form { flex-direction: column; } }

    .coding-overview {
      width: min(100%, 720px);
      border-radius: 14px;
      background: #202021;
      padding: 0.75rem;
    }

    .coding-overview-head {
      display: flex;
      justify-content: space-between;
      align-items: center;
      min-height: 34px;
      margin-bottom: 0.65rem;
    }

    .overview-tabs, .overview-range { display: flex; gap: 0.3rem; align-items: center; }
    .overview-tab, .overview-range span {
      border: 0;
      border-radius: 7px;
      padding: 0.28rem 0.55rem;
      background: transparent;
      color: var(--text-muted);
      font: 500 0.77rem var(--font-ui);
    }
    .overview-tab.active, .overview-range span.active {
      background: #383839;
      color: var(--text-primary);
    }

    .coding-stats {
      display: grid;
      grid-template-columns: repeat(3, minmax(0, 1fr));
      gap: 4px;
    }

    .coding-stat {
      min-height: 68px;
      padding: 0.62rem 0.68rem;
      border-radius: 8px;
      background: #363637;
      display: flex;
      flex-direction: column;
      justify-content: space-between;
      min-width: 0;
    }

    .coding-stat span {
      font-size: 0.72rem;
      color: #96928d;
    }
    .coding-stat strong {
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
      color: #f1efec;
      font-size: 0.9rem;
      font-weight: 560;
    }

    .coding-activity {
      display: grid;
      grid-template-columns: repeat(24, minmax(8px, 1fr));
      grid-auto-rows: 14px;
      gap: 4px;
      margin-top: 0.55rem;
    }

    .coding-activity span {
      min-width: 0;
      border-radius: 3px;
      background: #39393a;
    }
    .coding-activity span.warm { background: rgba(var(--accent-rgb), 0.48); }
    .coding-activity span.hot { background: var(--accent); }

    .coding-overview-foot {
      display: flex;
      justify-content: space-between;
      gap: 1rem;
      padding: 0.75rem 0.1rem 0.05rem;
      color: var(--text-muted);
      font-size: 0.69rem;
    }

    .composer-shell {
      position: relative;
      min-height: 58px;
      border-radius: 15px;
      border-color: #474749;
      padding-left: 0.8rem;
      padding-right: 0.55rem;
      background: #1c1c1d;
    }

    .composer-mascot {
      position: absolute;
      right: 13px;
      top: -43px;
      width: 58px;
      height: 46px;
      padding: 0;
      border: 0;
      background: transparent;
      cursor: pointer;
      z-index: 3;
      isolation: isolate;
    }

    .composer-mascot img {
      width: 54px;
      height: 44px;
      object-fit: contain;
      object-position: center;
      image-rendering: pixelated;
      image-rendering: crisp-edges;
      filter: drop-shadow(0 7px 0 rgba(0,0,0,0.24));
      transition: filter 0.16s ease;
      animation: mascot-idle 2.8s steps(2, end) infinite;
    }

    .composer-mascot:hover img,
    .composer-mascot:focus-visible img {
      filter: drop-shadow(0 7px 0 rgba(0,0,0,0.24)) drop-shadow(0 0 8px rgba(var(--accent-rgb), 0.45));
    }
    .composer-mascot:focus-visible {
      outline: 2px solid var(--accent);
      outline-offset: 3px;
      border-radius: 6px;
    }
    .mascot-prop {
      position: absolute;
      pointer-events: none;
      opacity: 0;
      image-rendering: pixelated;
    }
    .mascot-cap {
      top: 3px;
      left: 21px;
      width: 19px;
      height: 6px;
      border-top: 5px solid #1a1a1c;
      border-right: 8px solid transparent;
      transform: rotate(-4deg);
    }
    .mascot-cap::after {
      content: "";
      position: absolute;
      top: -2px;
      left: 13px;
      width: 10px;
      height: 3px;
      background: var(--accent);
    }
    .mascot-book {
      right: 1px;
      bottom: 1px;
      width: 22px;
      height: 13px;
      border: 3px solid #f26f3c;
      border-top-width: 2px;
      background: linear-gradient(90deg, #202024 46%, #f26f3c 47%, #f26f3c 53%, #202024 54%);
      transform: skewY(-7deg);
    }
    .mascot-ball {
      right: -1px;
      bottom: -2px;
      width: 14px;
      height: 14px;
      border: 2px solid #d7d7da;
      border-radius: 50%;
      background: radial-gradient(circle at 50% 45%, #25252a 0 3px, transparent 3px), #efeff1;
      box-shadow: inset 3px -3px #a7a7ad;
    }
    .composer-mascot[data-scene="cap"] .mascot-cap,
    .composer-mascot[data-scene="reading"] .mascot-book,
    .composer-mascot[data-scene="football"] .mascot-ball { opacity: 1; }
    .composer-mascot[data-scene="cap"] img { animation: mascot-tip-cap 1.2s steps(3, end) infinite; }
    .composer-mascot[data-scene="reading"] img { animation: mascot-read 1.7s steps(2, end) infinite; }
    .composer-mascot[data-scene="football"] img { animation: mascot-kick 1.35s steps(4, end) infinite; }
    .composer-mascot[data-scene="football"] .mascot-ball { animation: mascot-ball 1.35s steps(4, end) infinite; }
    .composer-mascot[data-scene="coding"] img { animation: mascot-code 0.95s steps(3, end) infinite; }
    .composer-mascot[data-scene="coding"]::before {
      content: "</>";
      position: absolute;
      top: -5px;
      right: -5px;
      color: var(--accent);
      font: 700 8px/1 var(--font-code);
      letter-spacing: -1px;
      animation: mascot-code-cue 0.95s steps(2, end) infinite;
    }
    .composer-mascot.is-working img { animation: mascot-work 0.7s steps(3, end) infinite; }
    .composer-mascot.is-working::after {
      content: "•••";
      position: absolute;
      top: -3px;
      right: -2px;
      color: var(--accent);
      font: 700 8px/1 var(--font-code);
      letter-spacing: 1px;
      animation: thinkingDots 1.2s steps(4, end) infinite;
    }
    @keyframes mascot-idle { 0%, 100% { transform: translateY(0); } 50% { transform: translateY(-2px); } }
    @keyframes mascot-tip-cap { 0%, 100% { transform: rotate(0); } 50% { transform: translateY(-2px) rotate(-5deg); } }
    @keyframes mascot-read { 0%, 100% { transform: translateY(0); } 50% { transform: translateY(1px) rotate(1deg); } }
    @keyframes mascot-kick { 0%, 100% { transform: translateX(0); } 45% { transform: translateX(4px) rotate(2deg); } 60% { transform: translateX(-2px); } }
    @keyframes mascot-ball { 0%, 40% { transform: translate(0, 0) rotate(0); } 75% { transform: translate(12px, -8px) rotate(90deg); } 100% { transform: translate(18px, 0) rotate(180deg); } }
    @keyframes mascot-code { 0%, 100% { transform: translateY(0) rotate(0); } 35% { transform: translateY(-2px) rotate(-2deg); } 70% { transform: translateY(1px) rotate(2deg); } }
    @keyframes mascot-code-cue { 0%, 100% { opacity: 0.35; transform: translateY(1px); } 50% { opacity: 1; transform: translateY(-2px); } }
    @keyframes mascot-work { 0%, 100% { transform: translate(0, 0); } 35% { transform: translate(-2px, -2px); } 70% { transform: translate(2px, 0); } }

    @media (prefers-reduced-motion: reduce) {
      .composer-mascot img,
      .composer-mascot .mascot-ball,
      .composer-mascot[data-scene="coding"]::before,
      .composer-mascot.is-working::after { animation: none; }
    }

    .workspace-content-wrap.has-open-file .composer-mascot {
      width: 48px;
      height: 39px;
      top: -36px;
    }
    .workspace-content-wrap.has-open-file .composer-mascot img {
      width: 46px;
      height: 37px;
    }

    @media (max-width: 760px) {
      .sidebar { width: 236px; }
      .coding-stats { grid-template-columns: repeat(2, minmax(0, 1fr)); }
      .coding-activity { grid-template-columns: repeat(18, minmax(8px, 1fr)); }
      .coding-overview-foot { flex-direction: column; gap: 0.25rem; }
      .workspace-content-wrap:not(.has-open-file) .chat-messages { padding-inline: 1rem; }
      .workspace-content-wrap:not(.has-open-file) .chat-input-row { width: calc(100% - 2rem); }
    }

    @media (prefers-reduced-motion: reduce) {
      .message { animation: none; }
    }
  </style>
</head>
<body>
  <!-- Ambient background glow elements -->
  <div class="ambient-glow" id="ambient-glow-1"></div>
  <div class="ambient-glow" id="ambient-glow-2"></div>
  <div class="ambient-glow" id="ambient-glow-3"></div>
  <div class="app">
    <!-- Sidebar -->
    <aside class="sidebar">
      <div id="file-sidebar-content">
        <label class="sidebar-search" for="file-search">
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="11" cy="11" r="7"></circle><line x1="20" y1="20" x2="16.5" y2="16.5"></line></svg>
          <input id="file-search" type="search" placeholder="Search project files" autocomplete="off">
        </label>
        <button class="sidebar-new-action" id="new-file" type="button" title="Create a new file">
          <svg width="15" height="15" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><line x1="12" y1="5" x2="12" y2="19"></line><line x1="5" y1="12" x2="19" y2="12"></line></svg>
          <span>New file</span>
        </button>
        <div class="sidebar-title">
          <h2>Project files</h2>
        </div>
        <div id="current-folder">
          <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path></svg>
          <span style="overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">Choose a save location</span>
        </div>
        <div class="file-list" id="file-list">
          <span class="hint">Loading files...</span>
        </div>
      </div>
      <div id="custom-sidebar-content" class="custom-sidebar-content" hidden></div>
    </aside>

    <!-- Main Workspace -->
    <div class="workspace">
      <header>
        <div class="top-brand">
          <button class="icon-btn-circle" id="toggle-files-btn" title="Toggle Files Panel" style="margin-right: 0.5rem; width: 26px; height: 26px; border: none; background: transparent; color: var(--text-secondary); display: flex; align-items: center; justify-content: center;">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="18" height="18" rx="2" ry="2"></rect><line x1="9" y1="3" x2="9" y2="21"></line></svg>
          </button>
          <span class="brand-dot"></span>
          CLAWIE
        </div>
        <div class="plan-pill">Workspace · <strong>Clawie Session</strong></div>
        <div class="view-switch" aria-label="Workspace view">
          <button class="view-tab active" id="code-view-tab" type="button" data-view="code">Code</button>
          <button class="view-tab" id="instance-view-tab" type="button" data-view="instance">Instance</button>
          <button class="view-tab" id="automations-view-tab" type="button" data-view="automations">Automations</button>
        </div>
        <div class="usage-container" id="usage-container" style="display: none; align-items: center; gap: 0.75rem; font-size: 0.75rem; border: 1px solid var(--border); border-radius: var(--radius-sm); padding: 0.3rem 0.6rem; background: rgba(255, 255, 255, 0.01);">
          <span style="color: var(--text-muted);">Session Usage:</span>
          <strong id="usage-text" style="color: var(--text-secondary);">0 / 12,000</strong>
          <div class="usage-bar-bg" style="width: 60px; height: 6px; background: rgba(255,255,255,0.08); border-radius: 99px; overflow: hidden; position: relative;">
            <div id="usage-bar-fill" style="width: 0%; height: 100%; background: var(--ok); border-radius: 99px; transition: width 0.3s ease, background 0.3s ease;"></div>
          </div>
          <span style="color: var(--text-muted); border-left: 1px solid var(--border); padding-left: 0.75rem;">Est. Cost:</span>
          <strong id="cost-text" style="color: var(--ok);">$0.0000</strong>
        </div>
        <div style="display: flex; align-items: center; gap: 0.75rem;">
          <div id="status" class="status-pill idle">Ready</div>
          <div id="terminal-connection" class="status-pill idle" title="Checking the terminal connection" style="display:none">Terminal: checking…</div>
          <button class="icon-btn-circle" id="toggle-folders-btn" title="Toggle Folders Panel">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="18" height="18" rx="2" ry="2"></rect><line x1="15" y1="3" x2="15" y2="21"></line></svg>
          </button>
          <button class="icon-btn-circle" id="settings-toggle" title="Settings">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"></circle><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"></path></svg>
          </button>
        </div>
      </header>
      
      <main>
        <div class="code-context-strip" id="code-context-strip">
          <div>
            <strong id="ctx-model">model</strong>
            <span class="ctx-sep">·</span>
            <span id="ctx-file">no file</span>
            <span class="ctx-sep">·</span>
            <span id="ctx-cost">$0.0000</span>
          </div>
          <div>
            <span class="ctx-ready" id="ctx-status">● Ready</span>
          </div>
        </div>
        <div class="workspace-content-wrap" id="code-workspace-split">
          <!-- Left Pane: Chat Panel -->
          <div class="chat-panel">
            <div class="chat-header" style="height: 44px; border-bottom: 1px solid var(--border); background: rgba(0,0,0,0.15); display: flex; align-items: center; justify-content: space-between; padding: 0 1rem; flex: none;">
              <span style="font-size: 0.85rem; font-weight: 600; color: var(--text-secondary); display: flex; align-items: center; gap: 0.5rem;">
                <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"></path></svg>
                Clawie Session
              </span>
              <button id="chat-clear-btn" class="icon-btn-circle" title="Clear Chat" style="width: 24px; height: 24px;">
                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"></polyline><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6m3 0V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"></path></svg>
              </button>
            </div>
            <div class="chat-messages" id="chat-messages">
              <div class="code-home" id="code-home">
                <div class="code-home-greeting">
                  <span class="code-home-mark" aria-hidden="true">✳</span>
                  <h1>What’s up next, Horatiu?</h1>
                </div>
                <section class="coding-overview" aria-label="Current Clawie coding session overview">
                  <div class="coding-overview-head">
                    <div class="overview-tabs">
                      <button class="overview-tab active" type="button">Overview</button>
                      <button class="overview-tab" type="button" disabled>Clawie Session</button>
                    </div>
                    <div class="overview-range" aria-label="Activity range"><span class="active">Now</span></div>
                  </div>
                  <div class="coding-stats">
                    <div class="coding-stat"><span>Workspace files</span><strong id="home-files">—</strong></div>
                    <div class="coding-stat"><span>Session tokens</span><strong id="home-tokens">0</strong></div>
                    <div class="coding-stat"><span>Estimated cost</span><strong id="home-cost">$0.0000</strong></div>
                    <div class="coding-stat"><span>Tasks sent</span><strong id="home-turns">0</strong></div>
                    <div class="coding-stat"><span>Active file</span><strong id="home-file">No file open</strong></div>
                    <div class="coding-stat"><span>Model</span><strong id="home-model">model</strong></div>
                  </div>
                  <div class="coding-activity" id="coding-activity" aria-label="Coding activity in this session"></div>
                  <div class="coding-overview-foot">
                    <span>Live data from this Clawie coding session</span>
                    <span id="home-workspace">Loading workspace…</span>
                  </div>
                </section>
                <section class="website-reader-card" aria-label="Read a website with Clawie">
                  <div class="website-reader-head">
                    <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="9"></circle><path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18"></path></svg>
                    <strong>Read a website</strong>
                  </div>
                  <p>Paste a public URL and Clawie will bring its useful structure and content into the coding conversation.</p>
                  <div class="website-reader-form">
                    <input id="website-reader-url" type="url" placeholder="https://example.com" aria-label="Website URL">
                    <button class="settings-btn-save" id="website-reader-btn" type="button">Read website</button>
                  </div>
                </section>
              </div>
            </div>
            <div class="chat-input-row">
              <div class="suggestions-row" style="display: flex; gap: 0.5rem; overflow-x: auto; padding-bottom: 0.1rem; scrollbar-width: none;">
                <button class="suggestion-chip" type="button" onclick="applySuggestion('Explain this code')">Explain</button>
                <button class="suggestion-chip" type="button" onclick="applySuggestion('Find bugs in this code')">Find bugs</button>
                <button class="suggestion-chip" type="button" onclick="applySuggestion('Write unit tests for this code')">Tests</button>
                <button class="suggestion-chip" type="button" onclick="applySuggestion('Refactor and clean this code')">Refactor</button>
                <button class="suggestion-chip" type="button" id="chip-explain-selection" style="display: none;" onclick="applySelectionSuggestion()">Explain selection</button>
              </div>
              <div class="composer-shell">
                <button class="composer-mascot" id="composer-mascot" type="button" data-scene="idle" title="Clawie is idle · click for another scene" aria-label="Clawie mascot, idle. Click to change scene.">
                  <img src="/clawie-mascot.png" alt="" aria-hidden="true">
                  <span class="mascot-prop mascot-cap" aria-hidden="true"></span>
                  <span class="mascot-prop mascot-book" aria-hidden="true"></span>
                  <span class="mascot-prop mascot-ball" aria-hidden="true"></span>
                </button>
                <span class="composer-model-chip" id="composer-model-chip" title="Active model">model</span>
                <textarea id="chat-input" rows="1" placeholder="Ask Clawie to create or edit code…"></textarea>
                <button class="icon-btn-circle" id="voice-input-btn" title="Start voice input" aria-label="Start voice input" style="width: 32px; height: 32px; border-radius: 50%; flex: none; display: flex; align-items: center; justify-content: center;">
                  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M12 1a3 3 0 0 0-3 3v8a3 3 0 0 0 6 0V4a3 3 0 0 0-3-3z"></path><path d="M19 10v2a7 7 0 0 1-14 0v-2"></path><line x1="12" y1="19" x2="12" y2="23"></line><line x1="8" y1="23" x2="16" y2="23"></line></svg>
                </button>
                <button class="icon-btn-round" id="chat-send" title="Send message" aria-label="Send message">
                  <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><line x1="22" y1="2" x2="11" y2="13"></line><polygon points="22 2 15 22 11 13 2 9 22 2"></polygon></svg>
                </button>
              </div>
              <div class="composer-hint">
                <label class="mascot-status-control" for="mascot-scene-select">
                  <span>Shrimp mood</span>
                  <select id="mascot-scene-select" aria-label="Choose the shrimp mascot status">
                    <option value="idle">Idle</option>
                    <option value="cap">Ready</option>
                    <option value="reading">Reading</option>
                    <option value="football">Football</option>
                    <option value="coding">Coding</option>
                  </select>
                </label>
                <span>Open file is used as context when relevant</span>
                <span>⌘/Ctrl+Enter send · Esc stop · ⌘/Ctrl+S save</span>
              </div>
            </div>
          </div>

          <div class="code-split-handle" id="code-split-handle" title="Drag to resize"></div>

          <!-- Right Pane: Code Editor Panel -->
          <div class="editor-panel" id="editor-panel" style="border: 1px solid var(--border); background: var(--bg-card); border-radius: var(--radius-lg); display: flex; flex-direction: column; overflow: hidden; box-shadow: var(--panel-shadow);">
            <div class="editor-header" style="height: 44px; border-bottom: 1px solid var(--border); background: rgba(0,0,0,0.15); display: flex; align-items: center; justify-content: space-between; padding: 0 0.75rem 0 0.65rem; flex: none; gap: 0.5rem;">
              <div class="editor-tabs">
                <div class="editor-tab empty" id="editor-tab">
                  <span class="dirty-dot" aria-hidden="true"></span>
                  <span class="tab-path" id="editor-tab-path"></span>
                  <span class="tab-name" id="editor-filename">No file open</span>
                </div>
              </div>
              <div style="display: flex; gap: 0.5rem; flex: none;">
                <button id="editor-diff-btn" class="accent-btn" style="width: auto; padding: 0.25rem 0.75rem; font-size: 0.75rem; display: none; background: var(--bg-hover); color: var(--text); border: 1px solid var(--border);">Show Diff</button>
                <button id="editor-save-btn" class="accent-btn" style="width: auto; padding: 0.25rem 0.75rem; font-size: 0.75rem; display: none;">Save</button>
              </div>
            </div>
            
            <div class="editor-content-container" style="flex: 1; position: relative; display: flex; flex-direction: row; background: var(--bg-code); overflow: hidden;">
              <div id="editor-placeholder" style="position: absolute; top: 0; left: 0; width: 100%; height: 100%; display: flex; flex-direction: column; align-items: center; justify-content: center; color: var(--text-muted); gap: 0.75rem; background: var(--bg-card); z-index: 5;">
                <svg width="36" height="36" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z"></path><polyline points="14 2 14 8 20 8"></polyline></svg>
                <span style="font-size: 0.9rem; color: var(--text-secondary); font-weight: 600;">No file open</span>
                <span style="font-size: 0.8rem; max-width: 260px; text-align: center; line-height: 1.4;">Open a file from the sidebar, or ask Clawie to create one in chat.</span>
                <div class="editor-empty-actions">
                  <button type="button" id="empty-new-file">New file</button>
                  <button type="button" id="empty-ask-clawie">Ask Clawie</button>
                </div>
              </div>
              
              <div id="editor-line-numbers" style="display: none; width: 45px; padding: 1rem 0; text-align: right; color: var(--text-muted); font-family: var(--font-code); font-size: 0.85rem; line-height: 1.5; background: rgba(0,0,0,0.25); border-right: 1px solid var(--border); user-select: none; overflow-y: hidden; box-sizing: border-box; padding-right: 0.75rem;">1</div>
              <textarea id="editor-textarea" style="display: none; flex: 1; height: 100%; background: transparent; border: none; outline: none; resize: none; color: var(--editor-text); font-family: var(--font-code); font-size: 0.85rem; line-height: 1.5; padding: 1rem; box-sizing: border-box; overflow-y: auto; white-space: pre; overflow-wrap: normal;" spellcheck="false"></textarea>
              
              <div id="diff-container" style="display: none; flex: 1; height: 100%; flex-direction: row; background: var(--bg-code); overflow: hidden; width: 100%;">
                <div style="flex: 1; display: flex; flex-direction: column; height: 100%; overflow: hidden; border-right: 1px solid var(--border);">
                  <div style="background: rgba(255,255,255,0.03); padding: 0.25rem 0.5rem; font-size: 0.7rem; color: var(--text-muted); text-transform: uppercase; font-weight: bold; border-bottom: 1px solid var(--border);">Original</div>
                  <pre id="diff-left" style="flex: 1; margin: 0; padding: 1rem; overflow: auto; font-family: var(--font-code); font-size: 0.85rem; line-height: 1.5; white-space: pre; color: var(--editor-text); box-sizing: border-box;"></pre>
                </div>
                <div style="flex: 1; display: flex; flex-direction: column; height: 100%; overflow: hidden;">
                  <div style="background: rgba(255,255,255,0.03); padding: 0.25rem 0.5rem; font-size: 0.7rem; color: var(--text-muted); text-transform: uppercase; font-weight: bold; border-bottom: 1px solid var(--border);">Edited</div>
                  <pre id="diff-right" style="flex: 1; margin: 0; padding: 1rem; overflow: auto; font-family: var(--font-code); font-size: 0.85rem; line-height: 1.5; white-space: pre; color: var(--editor-text); box-sizing: border-box;"></pre>
                </div>
              </div>
            </div>
          </div>
        </div>
        <section class="instance-page" id="instance-page" hidden>
          <div class="instance-stage" aria-label="Running Clawie instance">
            <div class="instance-titlebar">
              <span>Pixel Agents</span>
              <div class="zoom-stack">
                <button class="zoom-btn" id="instance-zoom-in" type="button" title="Zoom in">+</button>
                <button class="zoom-btn" id="instance-zoom-out" type="button" title="Zoom out">-</button>
              </div>
            </div>
            <div class="pixel-map">
              <div class="instance-room-grid" id="instance-room-grid"></div>
            </div>
          </div>
          <aside class="instance-panel">
            <div class="instance-panel-header">
              <h2>Running Instance</h2>
              <p>Local Clawie WebUI server and workspace status.</p>
            </div>
            <div class="instance-metrics">
              <div class="metric-row">
                <div class="metric-label">Server</div>
                <div class="metric-value live">Live on 127.0.0.1</div>
              </div>
              <div class="metric-row">
                <div class="metric-label">Mode</div>
                <div class="metric-value">Local browser workspace</div>
              </div>
              <div class="metric-row">
                <div class="metric-label">Folder</div>
                <div class="metric-value" id="instance-folder">Choose a save location</div>
              </div>
              <div class="metric-row">
                <div class="metric-label">Open File</div>
                <div class="metric-value" id="instance-file">No file open</div>
              </div>
              <div class="metric-row">
                <div class="metric-label">Model</div>
                <div class="metric-value" id="instance-model">gpt-4.1</div>
              </div>
              <div class="metric-row">
                <div class="metric-label">Usage</div>
                <div class="metric-value" id="instance-usage">0 tokens · $0.0000</div>
              </div>
              <div class="metric-row">
                <div class="instance-list-header">
                  <div>
                    <div class="metric-label">Open Clawie Instances</div>
                    <div class="metric-value" id="instance-count">Scanning...</div>
                  </div>
                  <button class="instance-refresh" id="instance-refresh" type="button">Refresh</button>
                </div>
              </div>
              <div class="process-list" id="process-list">
                <div class="process-empty">Scanning this computer for open Clawie CLI sessions...</div>
              </div>
            </div>
          </aside>
        </section>
        <section class="automations-page" id="automations-page" hidden>
          <div class="automation-builder-container">
            <!-- Left Panel: Flow Canvas -->
            <div class="automation-canvas">
              <div class="canvas-header">
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <h3 id="auto-workflow-title">Automation Flow</h3>
                  <span class="canvas-subtitle">Build a flow, save it, then <strong>Run once</strong> with the real Clawie agent.</span>
                  <input type="text" id="auto-workflow-name" value="Untitled workflow" placeholder="Workflow name" style="max-width: 280px; margin-top: 0.25rem; font-size: 0.8rem;">
                  <input type="hidden" id="auto-workflow-id" value="">
                </div>
                <div class="canvas-actions" style="display: flex; flex-wrap: wrap; gap: 0.4rem; align-items: center;">
                  <button class="settings-btn-secondary" id="auto-btn-new" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem;">New</button>
                  <button class="settings-btn-secondary" id="auto-btn-clear" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem;">Reset</button>
                  <button class="settings-btn-save" id="auto-btn-save-server" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem;">Save</button>
                  <button class="accent-btn" id="auto-btn-run" type="button" style="padding: 0.35rem 0.9rem; font-size: 0.75rem; width: auto;">▶ Run once</button>
                  <div class="dropdown-container" style="position: relative; display: inline-block;">
                    <button class="settings-btn-secondary" id="auto-btn-save" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem; display: flex; align-items: center; gap: 0.25rem;">
                      Export <span style="font-size: 0.6rem;">▼</span>
                    </button>
                    <div class="dropdown-menu" id="workflow-save-dropdown" style="display: none; position: absolute; right: 0; top: 100%; margin-top: 0.5rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-md); box-shadow: var(--panel-shadow); z-index: 100; min-width: 180px; overflow: hidden;">
                      <button class="dropdown-item" type="button" id="btn-save-json" style="width: 100%; text-align: left; background: none; border: none; padding: 0.6rem 1rem; color: var(--text-primary); font-size: 0.75rem; cursor: pointer;">Save as JSON file</button>
                      <button class="dropdown-item" type="button" id="btn-save-clawie" style="width: 100%; text-align: left; background: none; border: none; padding: 0.6rem 1rem; color: var(--text-primary); font-size: 0.75rem; cursor: pointer; border-top: 1px solid var(--border);">Also cache in browser</button>
                    </div>
                  </div>
                </div>
              </div>
              
              <!-- 2D Canvas Workspace -->
              <div class="automation-workspace-container" style="position: relative; width: 100%; height: 580px; background: #070708; border: 1px solid var(--border); border-radius: var(--radius-lg); overflow: hidden; user-select: none;">
                <!-- Grid background overlay -->
                <div id="canvas-grid-overlay" style="position: absolute; top: 0; left: 0; width: 100%; height: 100%; pointer-events: auto; background-image: radial-gradient(rgba(255, 255, 255, 0.05) 1px, transparent 0); background-size: 20px 20px; z-index: 0; cursor: grab;"></div>
                
                <div class="automation-canvas-viewport" id="canvas-viewport" style="width: 100%; height: 100%; overflow: hidden; position: relative;">
                  <!-- SVG Connection Layer -->
                  <svg id="connection-svg" style="position: absolute; top: 0; left: 0; width: 3000px; height: 3000px; pointer-events: none; z-index: 1; transform-origin: 0 0; transition: transform 0.05s ease-out;">
                  </svg>
                  
                  <!-- Draggable Node Layer -->
                  <div id="nodes-layer" style="position: absolute; width: 3000px; height: 3000px; top: 0; left: 0; transform-origin: 0 0; z-index: 2; transition: transform 0.05s ease-out;">
                    <!-- Trigger Node -->
                    <div class="flow-node trigger-node" id="trigger-node-main" style="position: absolute; left: 50px; top: 120px;">
                      <div class="node-header">
                        <div class="node-icon">⚡</div>
                        <div class="node-title-wrap">
                          <span class="node-label">TRIGGER</span>
                          <strong class="node-name" id="auto-trigger-name">On File Save</strong>
                        </div>
                      </div>
                      <div class="node-body" id="auto-trigger-body">
                        <label>File Glob Path Match</label>
                        <input type="text" value="**/*.rs" placeholder="e.g. **/*.rs" id="auto-input-trigger-glob">
                      </div>
                    </div>

                    <!-- Action Node 1 -->
                    <div class="flow-node action-node ai-agent-node" id="action-node-1" style="position: absolute; left: 360px; top: 120px;">
                      <div class="node-header">
                        <div class="node-icon" style="background: rgba(59, 130, 246, 0.1); color: #3b82f6;">🤖</div>
                        <div class="node-title-wrap">
                          <span class="node-label" style="color: #3b82f6;">ACTION (AI RUNNER)</span>
                          <strong class="node-name">Clawie Code Auditor</strong>
                        </div>
                        <button class="node-remove-btn" type="button" onclick="removeActionNode('action-node-1')">&times;</button>
                      </div>
                      <div class="node-body">
                        <label>AI Prompt Goal</label>
                        <textarea rows="2" placeholder="Explain the goal for the agent..." class="auto-node-val">Audits the saved Rust file for code quality issues and ensures it complies with CLAWIE.md coding standards.</textarea>
                        
                        <!-- Expandable Settings -->
                        <details class="node-settings-details" style="margin-top: 0.5rem; font-size: 0.7rem; border-top: 1px dashed var(--border); padding-top: 0.5rem;">
                          <summary style="cursor: pointer; color: var(--text-muted); user-select: none;">⚙️ Fail-safe Guards & Settings</summary>
                          <div style="margin-top: 0.35rem; display: flex; flex-direction: column; gap: 0.25rem; padding-left: 0.5rem;">
                            <label style="display: flex; align-items: center; gap: 0.35rem; color: var(--text-muted);">
                              <input type="checkbox" class="node-opt-retry" style="margin: 0;"> Auto-retry on failure (up to 3 times)
                            </label>
                            <label style="display: flex; align-items: center; gap: 0.35rem; color: var(--text-muted);">
                              <input type="checkbox" class="node-opt-continue" style="margin: 0;"> Continue workflow on error
                            </label>
                          </div>
                        </details>

                        <!-- Node Simulation & Payload Inspector -->
                        <div class="node-simulator" style="margin-top: 0.5rem; display: flex; flex-direction: column; gap: 0.25rem; border-top: 1px dashed var(--border); padding-top: 0.5rem;">
                          <div style="display: flex; justify-content: space-between; align-items: center;">
                            <span style="font-size: 0.7rem; color: var(--text-muted);">🔬 Payload Inspector</span>
                            <button class="node-sim-btn" type="button" style="padding: 0.15rem 0.4rem; font-size: 0.65rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); cursor: pointer; color: var(--text-primary); transition: all 0.2s;" onclick="simulateNode('action-node-1')">▶️ Simulate Node</button>
                          </div>
                          <div class="node-inspector-payload" style="display: none; background: rgba(0,0,0,0.2); border: 1px solid var(--border); border-radius: var(--radius-sm); padding: 0.4rem; font-family: monospace; font-size: 0.65rem; color: #10b981; max-height: 100px; overflow-y: auto; margin-top: 0.25rem;">
                          </div>
                        </div>
                      </div>
                    </div>
                  </div>
                </div>
                
                <!-- Zoom Controls Overlay -->
                <div style="position: absolute; bottom: 1rem; left: 1rem; z-index: 10; display: flex; gap: 0.35rem;">
                  <button class="settings-btn-secondary" onclick="adjustZoom(0.1)" type="button" style="padding: 0.4rem 0.6rem; font-size: 0.7rem; font-weight: bold; background: var(--bg-card);">➕ Zoom In</button>
                  <button class="settings-btn-secondary" onclick="adjustZoom(-0.1)" type="button" style="padding: 0.4rem 0.6rem; font-size: 0.7rem; font-weight: bold; background: var(--bg-card);">➖ Zoom Out</button>
                  <button class="settings-btn-secondary" onclick="resetZoom()" type="button" style="padding: 0.4rem 0.6rem; font-size: 0.7rem; font-weight: bold; background: var(--bg-card);">🔄 Center</button>
                </div>
              </div>
            </div>

            <!-- Right Panel: Toolbox -->
            <div class="automation-toolbox">
              <h3>Workflows</h3>
              <p class="toolbox-desc">Saved under <code>~/.claw/automations</code>. Run once uses the real Clawie agent.</p>

              <div class="toolbox-section">
                <h4>My workflows</h4>
                <div id="auto-workflow-list" style="display: flex; flex-direction: column; gap: 0.35rem; max-height: 160px; overflow-y: auto; margin-bottom: 0.75rem;">
                  <span class="hint" style="font-size: 0.72rem;">Loading…</span>
                </div>
              </div>

              <div class="toolbox-section">
                <h4>Run history</h4>
                <div id="auto-run-history" style="display: flex; flex-direction: column; gap: 0.4rem; max-height: 180px; overflow-y: auto; margin-bottom: 0.75rem;">
                  <span class="hint" style="font-size: 0.72rem;">No runs yet. Click Run once.</span>
                </div>
                <pre id="auto-run-detail" style="display: none; font-size: 0.68rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); padding: 0.5rem; max-height: 140px; overflow: auto; white-space: pre-wrap; color: var(--text-secondary);"></pre>
              </div>
              
              <!-- Preset Templates -->
              <div class="toolbox-section">
                <h4>Templates (working)</h4>
                <div class="template-presets-grid">
                  <button class="template-chip" type="button" id="tpl-manual-task">
                    <strong>▶ Manual Task</strong>
                    <span>Run an AI task once</span>
                  </button>
                  <button class="template-chip" type="button" id="tpl-code-guard">
                    <strong>🛡️ Code Guard</strong>
                    <span>Audit code (run once)</span>
                  </button>
                  <button class="template-chip" type="button" id="tpl-cron-runner">
                    <strong>⏱️ Cron Runner</strong>
                    <span>Scheduled task shape</span>
                  </button>
                  <button class="template-chip" type="button" id="tpl-auto-sync">
                    <strong>🔄 Daily Commit Sync</strong>
                    <span>Summary template</span>
                  </button>
                </div>
              </div>

              <!-- Available Triggers -->
              <div class="toolbox-section" style="margin-top: 1.25rem;">
                <h4>2. Triggers</h4>
                <div class="tools-grid">
                  <div class="tool-item" id="tool-trigger-file">
                    <span class="tool-icon">📁</span>
                    <div>
                      <strong>On File Save</strong>
                      <span>Triggers on file edits</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-trigger-cron">
                    <span class="tool-icon">⏱️</span>
                    <div>
                      <strong>Cron Schedule</strong>
                      <span>Interval-based task</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-trigger-git">
                    <span class="tool-icon">🐙</span>
                    <div>
                      <strong>Git Pre-commit</strong>
                      <span>Guard local commits</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-trigger-webhook">
                    <span class="tool-icon">🔌</span>
                    <div>
                      <strong>Webhook Endpoint</strong>
                      <span>Trigger via HTTP requests</span>
                    </div>
                  </div>
                </div>
              </div>

              <!-- Available Actions -->
              <div class="toolbox-section" style="margin-top: 1.25rem;">
                <h4>3. Actions</h4>
                <div class="tools-grid">
                  <div class="tool-item" id="tool-action-agent">
                    <span class="tool-icon" style="color: #3b82f6;">🤖</span>
                    <div>
                      <strong>Clawie AI Agent</strong>
                      <span>Instruct autonomous coder</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-custom-agent">
                    <span class="tool-icon" style="color: #8b5cf6;">🧠</span>
                    <div>
                      <strong>Create Simple Agent</strong>
                      <span>Define custom persona & tasks</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-email">
                    <span class="tool-icon" style="color: #ea580c;">📧</span>
                    <div>
                      <strong>Answer Email</strong>
                      <span>Auto-respond with AI draft</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-summarize">
                    <span class="tool-icon" style="color: #06b6d4;">📝</span>
                    <div>
                      <strong>Summarize Text</strong>
                      <span>Extract highlights or items</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-slack">
                    <span class="tool-icon" style="color: #ec4899;">💬</span>
                    <div>
                      <strong>Draft Slack Message</strong>
                      <span>Send alerts to Slack channels</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-http">
                    <span class="tool-icon" style="color: #38bdf8;">🌐</span>
                    <div>
                      <strong>API Request</strong>
                      <span>Call external REST APIs</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-nested">
                    <span class="tool-icon" style="color: #fb7185;">📦</span>
                    <div>
                      <strong>Nested Flow</strong>
                      <span>Invoke another task-flow</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-routing">
                    <span class="tool-icon" style="color: #fbbf24;">🔀</span>
                    <div>
                      <strong>Routing Guard</strong>
                      <span>Conditional branch splitter</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-iterator">
                    <span class="tool-icon" style="color: #34d399;">🔄</span>
                    <div>
                      <strong>Batch Iterator</strong>
                      <span>Loop over items or files</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-bash">
                    <span class="tool-icon" style="color: #10b981;">💻</span>
                    <div>
                      <strong>Shell Script</strong>
                      <span>Execute a terminal command</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-notify">
                    <span class="tool-icon" style="color: #f59e0b;">✉️</span>
                    <div>
                      <strong>Send Notification</strong>
                      <span>Emit system sound or alert</span>
                    </div>
                  </div>
                  <div class="tool-item" id="tool-action-sticky">
                    <span class="tool-icon" style="color: #fde047;">📌</span>
                    <div>
                      <strong>Add Sticky Note</strong>
                      <span>Annotate your flow canvas</span>
                    </div>
                  </div>
                </div>
              </div>
            </div>
          </div>
          <!-- Secret coming soon mode overlay removed -->
          
          <!-- Slide-out Configuration Drawer Panel -->
          <div id="node-config-drawer" style="position: absolute; top: 0; right: -400px; width: 380px; height: 100%; background: var(--bg-card); border-left: 1px solid var(--border); z-index: 1000; transition: right 0.3s cubic-bezier(0.4, 0, 0.2, 1); box-shadow: -10px 0 30px rgba(0,0,0,0.6); padding: 1.5rem; display: flex; flex-direction: column; gap: 1rem; overflow-y: auto;">
            <div style="display: flex; justify-content: space-between; align-items: center; border-bottom: 1px solid var(--border); padding-bottom: 0.75rem;">
              <h3 id="drawer-node-title" style="margin: 0; font-size: 1.1rem; color: var(--text-primary);">Configure Node</h3>
              <button onclick="closeDrawer()" type="button" style="background: none; border: none; font-size: 1.5rem; color: var(--text-muted); cursor: pointer; transition: color 0.2s;" onmouseover="this.style.color='var(--text-primary)'" onmouseout="this.style.color='var(--text-muted)'">&times;</button>
            </div>
            <div id="drawer-node-body" style="flex: 1; display: flex; flex-direction: column; gap: 1rem;">
              <!-- Config inputs go here -->
            </div>
            <div style="display: flex; gap: 0.5rem; justify-content: flex-end; border-top: 1px solid var(--border); padding-top: 0.75rem;">
              <button onclick="closeDrawer()" type="button" class="settings-btn-secondary" style="padding: 0.5rem 1rem; font-size: 0.75rem;">Cancel</button>
              <button onclick="saveDrawerSettings()" type="button" class="settings-btn-save" style="padding: 0.5rem 1rem; font-size: 0.75rem;">Apply Changes</button>
            </div>
          </div>
        </section>
      </main>
    </div>

    <!-- Right Sidebar for Folder Selection -->
    <aside class="right-sidebar collapsed">
      <div class="right-sidebar-title">
        <h2>Folders</h2>
      </div>
      
      <div class="field-wrap" style="min-width: 0;">
        <select id="location-preset" size="8" aria-label="Save location preset"></select>
      </div>

      <div class="field-wrap" style="min-width: 0; display: flex; flex-direction: column; gap: 0.5rem;">
        <button id="choose-folder-btn" class="accent-btn">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z"></path></svg>
          Choose Folder...
        </button>
      </div>

      <div class="field-wrap" style="min-width: 0; display: flex; flex-direction: column; gap: 0.25rem;">
        <label for="location-path" style="font-size: 0.65rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.05em; color: var(--text-muted);">Folder Path</label>
        <input id="location-path" placeholder="/absolute/path/to/folder" autocomplete="off">
      </div>
      <div class="hint" style="font-size: 0.7rem; padding: 0.5rem 0; margin-top: auto;">Double-click a folder preset to load its files.</div>
    </aside>
  </div>

  <div id="drop-overlay" style="display: none; position: fixed; top: 0; left: 0; width: 100vw; height: 100vh; background: rgba(var(--accent-rgb), 0.15); backdrop-filter: blur(8px); border: 4px dashed var(--accent); z-index: 10000; align-items: center; justify-content: center; pointer-events: none; transition: all 0.2s ease;">
    <div style="text-align: center; color: var(--text-primary); background: var(--bg-card); padding: 2rem; border-radius: var(--radius-lg); border: 1px solid var(--border); box-shadow: 0 20px 40px rgba(0,0,0,0.5);">
      <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="var(--accent)" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="margin-bottom: 1rem;"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path><polyline points="17 8 12 3 7 8"></polyline><line x1="12" y1="3" x2="12" y2="15"></line></svg>
      <h3>Drop files to add to workspace</h3>
      <p style="font-size: 0.8rem; color: var(--text-muted); margin-top: 0.5rem;">They will be saved to the selected folder</p>
    </div>
  </div>

  <div id="agent-context-menu" class="agent-menu" hidden>
    <button type="button" data-agent-action="logs">Open logs</button>
    <button type="button" data-agent-action="copy-pid">Copy PID</button>
    <button type="button" data-agent-action="refresh">Refresh instances</button>
    <button type="button" data-agent-action="terminate" class="danger">Terminate CLI</button>
  </div>

  <!-- Settings Modal Overlay -->
  <div id="settings-modal" class="modal-overlay" hidden>
    <div class="modal-content">
      <div class="modal-header" style="border-bottom: none; padding-bottom: 0.5rem;">
        <h3>Settings</h3>
        <button id="settings-close" class="close-btn">&times;</button>
      </div>
      
      <!-- Tab Buttons Header -->
      <div class="settings-tabs">
        <button class="settings-tab-btn active" type="button" data-tab="tab-appearance">Appearance</button>
        <button class="settings-tab-btn" type="button" data-tab="tab-provider">AI Provider</button>
        <button class="settings-tab-btn" type="button" data-tab="tab-connections">Deploy</button>
        <button class="settings-tab-btn" type="button" data-tab="tab-limits">Lean & Limits</button>
      </div>

      <div class="modal-body">
        <!-- Appearance Tab Pane -->
        <div id="tab-appearance" class="settings-tab-content active">
          <div class="settings-pane-grid">
            <div class="settings-group">
              <label for="settings-app-theme">App Theme</label>
              <select id="settings-app-theme">
                <option value="dark">Dark</option>
                <option value="light">Light</option>
                <option value="graphite">Graphite</option>
                <option value="contrast">High Contrast</option>
                <option value="tokyo-night">Tokyo Night</option>
                <option value="dracula">Dracula</option>
                <option value="nord">Nord</option>
                <option value="synthwave">Synthwave '84</option>
              </select>
            </div>
            <div class="settings-group">
              <label>Accent Color</label>
              <div style="display: flex; flex-direction: column; gap: 0.5rem;">
                <div class="theme-options">
                  <button class="theme-opt orange active" type="button" data-color="orange" title="Orange"></button>
                  <button class="theme-opt blue" type="button" data-color="blue" title="Blue"></button>
                  <button class="theme-opt purple" type="button" data-color="purple" title="Purple"></button>
                  <button class="theme-opt green" type="button" data-color="green" title="Green"></button>
                </div>
                <div style="display: flex; align-items: center; gap: 0.5rem; margin-top: 0.25rem;">
                  <input type="checkbox" id="settings-custom-accent-toggle">
                  <label for="settings-custom-accent-toggle" style="font-size: 0.65rem; text-transform: none; font-weight: normal; margin: 0; color: var(--text-muted);">Custom Color</label>
                  <input type="color" id="settings-custom-accent-color" value="#f97316" style="width: 28px; height: 20px; padding: 0; border: none; border-radius: 3px; cursor: pointer; background: transparent;">
                </div>
              </div>
            </div>
            <div class="settings-group">
              <label for="settings-font-ui">UI Font</label>
              <select id="settings-font-ui">
                <option value="inter">Inter (Default)</option>
                <option value="outfit">Outfit</option>
                <option value="fira-sans">Fira Sans</option>
                <option value="system">System UI</option>
              </select>
            </div>
            <div class="settings-group">
              <label for="settings-font-code">Code Editor Font</label>
              <select id="settings-font-code">
                <option value="jetbrains">JetBrains Mono</option>
                <option value="fira-code">Fira Code</option>
                <option value="source-code">Source Code Pro</option>
                <option value="monospace">System Monospace</option>
              </select>
            </div>
            <div class="settings-group">
              <label for="settings-layout-density">Layout Density</label>
              <select id="settings-layout-density">
                <option value="comfortable">Comfortable</option>
                <option value="compact">Compact</option>
              </select>
            </div>
            <div class="settings-group">
              <label for="settings-sidebar-layout">Sidebar Layout</label>
              <select id="settings-sidebar-layout">
                <option value="expanded">Expanded Sidebar</option>
                <option value="slim">Slim Sidebar</option>
              </select>
            </div>
            <div class="settings-group">
              <label for="settings-left-sidebar-content">Left Sidebar Content</label>
              <select id="settings-left-sidebar-content">
                <option value="files">File Explorer</option>
                <option value="custom">Custom Panels</option>
                <option value="hidden">Hide Left Sidebar</option>
              </select>
            </div>
            <div id="custom-sidebar-settings" class="settings-group settings-wide" hidden>
              <label>Custom Left Panels</label>
              <p class="settings-help">Add text panels to replace the File Explorer on the left side.</p>
              <div style="display: grid; grid-template-columns: minmax(120px, 0.6fr) minmax(180px, 1.4fr) auto; gap: 0.5rem; margin-top: 0.5rem; align-items: start;">
                <input id="custom-sidebar-title" placeholder="Panel title" maxlength="80">
                <textarea id="custom-sidebar-body" placeholder="What should appear in this panel?" maxlength="1000" rows="2" style="resize: vertical;"></textarea>
                <button id="custom-sidebar-add" class="settings-btn-secondary" type="button" style="padding: 0.45rem 0.7rem;">Add</button>
              </div>
              <div id="custom-sidebar-items" style="display: flex; flex-direction: column; gap: 0.4rem; margin-top: 0.65rem;"></div>
            </div>
            <div class="settings-group settings-wide" style="display: flex; flex-direction: column; gap: 0.5rem;">
              <label>Effects & Animations</label>
              <div style="display: flex; flex-direction: column; gap: 0.5rem; margin-top: 0.25rem;">
                <div style="display: flex; align-items: center; gap: 0.5rem;">
                  <input type="checkbox" id="settings-ambient-glow" checked>
                  <label for="settings-ambient-glow" style="font-size: 0.72rem; text-transform: none; font-weight: normal; margin: 0; color: var(--text-secondary);">Ambient Background Glow Orbs</label>
                </div>
                <div style="display: flex; align-items: center; gap: 0.5rem;">
                  <input type="checkbox" id="settings-terminal-glow">
                  <label for="settings-terminal-glow" style="font-size: 0.72rem; text-transform: none; font-weight: normal; margin: 0; color: var(--text-secondary);">Terminal CRT Glow & Scanlines</label>
                </div>
                <div style="display: flex; align-items: center; gap: 0.5rem;">
                  <input type="checkbox" id="settings-status-pulsate" checked>
                  <label for="settings-status-pulsate" style="font-size: 0.72rem; text-transform: none; font-weight: normal; margin: 0; color: var(--text-secondary);">Pulsating Status Indicator Aura</label>
                </div>
              </div>
            </div>
          </div>
        </div>

        <!-- AI Provider Tab Pane -->
        <div id="tab-provider" class="settings-tab-content">
          <div class="settings-pane-grid">
            <div class="settings-group settings-wide">
              <label>Terminal Connection</label>
              <div style="display: flex; align-items: center; gap: 0.75rem; flex-wrap: wrap; margin-top: 0.3rem;">
                <span id="terminal-connection-detail" class="settings-help">Checking the provider available to the terminal…</span>
                <button id="terminal-connection-test-btn" class="settings-btn-secondary" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem;">Test Terminal Connection</button>
              </div>
            </div>
            <div class="settings-group">
              <label for="settings-provider">Active Provider</label>
              <select id="settings-provider">
                <option value="anthropic">Anthropic (Claude)</option>
                <option value="openai">OpenAI (ChatGPT)</option>
                <option value="gemini">Google (Gemini)</option>
                <option value="xai">xAI (Grok)</option>
                <option value="kimi">Moonshot AI (Kimi)</option>
                <option value="openrouter">OpenRouter</option>
                <option value="nous">Nous Research</option>
              </select>
            </div>
            <div class="settings-group settings-wide">
              <label for="settings-model">Active AI Model</label>
              <div class="provider-catalog-tools">
                <input id="settings-model-search" type="search" placeholder="Filter loaded models" autocomplete="off" aria-label="Filter loaded models">
                <button id="settings-load-models-btn" class="settings-btn-secondary" type="button">Load models</button>
              </div>
              <select id="settings-model">
                <option value="claude-3-5-sonnet">claude-3-5-sonnet</option>
                <option value="gpt-4o">gpt-4o</option>
                <option value="gemini-1.5-pro">gemini-1.5-pro</option>
                <option value="gemini-1.5-flash">gemini-1.5-flash</option>
                <option value="gemini-2.0-pro">gemini-2.0-pro</option>
                <option value="gemini-2.0-flash">gemini-2.0-flash</option>
                <option value="gemini-3.5-flash">gemini-3.5-flash</option>
                <option value="grok-3">grok-3</option>
                <option value="grok-2">grok-2</option>
                <option value="moonshot-v1-auto">moonshot-v1-auto</option>
                <option value="moonshot-v1-32k">moonshot-v1-32k</option>
                <option value="moonshot-v1-128k">moonshot-v1-128k</option>
                <option value="gpt-4.1">gpt-4.1</option>
              </select>
              <div id="settings-model-status" class="provider-model-status">Choose OpenRouter or Nous Research, add its key, then load the models available to that key.</div>
            </div>
            <div class="settings-group settings-wide">
              <label>Connections</label>
              <div style="display: flex; flex-direction: column; gap: 0.75rem; margin-top: 0.25rem;">
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-openai-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">OpenAI API Key</label>
                  <div class="password-input-wrapper">
                    <input id="settings-openai-key" type="password" placeholder="sk-..." autocomplete="off">
                    <button class="password-toggle-btn" type="button" data-target="settings-openai-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-anthropic-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Anthropic API Key</label>
                  <div class="password-input-wrapper">
                    <input id="settings-anthropic-key" type="password" placeholder="sk-ant-..." autocomplete="off">
                    <button class="password-toggle-btn" type="button" data-target="settings-anthropic-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-gemini-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Gemini API Key</label>
                  <div class="password-input-wrapper">
                    <input id="settings-gemini-key" type="password" placeholder="AIzaSy..." autocomplete="off">
                    <button class="password-toggle-btn" type="button" data-target="settings-gemini-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-openai-url" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Custom OpenAI Base URL (optional)</label>
                  <input id="settings-openai-url" placeholder="https://api.openai.com/v1" autocomplete="off">
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-gemini-url" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Custom Gemini Base URL (optional)</label>
                  <input id="settings-gemini-url" placeholder="https://generativelanguage.googleapis.com/v1beta/openai" autocomplete="off">
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-xai-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">xAI API Key (Grok)</label>
                  <div class="password-input-wrapper">
                    <input id="settings-xai-key" type="password" placeholder="xai-..." autocomplete="off">
                    <button class="password-toggle-btn" type="button" data-target="settings-xai-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-xai-url" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Custom xAI Base URL (optional)</label>
                  <input id="settings-xai-url" placeholder="https://api.x.ai/v1" autocomplete="off">
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-kimi-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Moonshot API Key (Kimi)</label>
                  <div class="password-input-wrapper">
                    <input id="settings-kimi-key" type="password" placeholder="sk-..." autocomplete="off">
                    <button class="password-toggle-btn" type="button" data-target="settings-kimi-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                </div>
                <div style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-kimi-url" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Custom Moonshot Base URL (optional)</label>
                  <input id="settings-kimi-url" placeholder="https://api.moonshot.cn/v1" autocomplete="off">
                </div>
                <div class="provider-key-row" data-provider-key="openrouter" style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-openrouter-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">OpenRouter API Key</label>
                  <div class="password-input-wrapper">
                    <input id="settings-openrouter-key" type="password" placeholder="sk-or-v1-…" autocomplete="new-password">
                    <button class="password-toggle-btn" type="button" data-target="settings-openrouter-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                  <span id="settings-openrouter-key-state" class="settings-help">Not saved</span>
                </div>
                <div class="provider-key-row" data-provider-key="nous" style="display: flex; flex-direction: column; gap: 0.25rem;">
                  <label for="settings-nous-key" style="font-size: 0.65rem; color: var(--text-muted); text-transform: none; letter-spacing: normal;">Nous Research API Key</label>
                  <div class="password-input-wrapper">
                    <input id="settings-nous-key" type="password" placeholder="Enter Nous API key" autocomplete="new-password">
                    <button class="password-toggle-btn" type="button" data-target="settings-nous-key" title="Toggle visibility">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>
                    </button>
                  </div>
                  <span id="settings-nous-key-state" class="settings-help">Not saved</span>
                </div>
                <div style="display: flex; align-items: center; gap: 1rem; margin-top: 0.25rem;">
                  <button id="settings-test-conn-btn" class="settings-btn-secondary" type="button" style="padding: 0.35rem 0.75rem; font-size: 0.75rem;">Test Connection</button>
                  <div id="settings-conn-status-container" class="settings-connection-status" style="display: none;">
                    <span class="status-dot"></span>
                    <span id="settings-conn-status-text">Disconnected</span>
                  </div>
                </div>
              </div>
            </div>
          </div>
        </div>

        <!-- Developer Connections Tab Pane -->
        <div id="tab-connections" class="settings-tab-content">
          <div class="settings-pane-grid">
            <div class="settings-group settings-wide">
              <label>Developer connections</label>
              <p class="settings-help">Clawie uses the GitHub and Vercel CLIs already authenticated on this Mac. Keys never enter the Web UI.</p>
              <div class="developer-workspace">
                <span>WORKSPACE</span>
                <span id="developer-connection-workspace">Choose a workspace</span>
              </div>
              <div class="developer-connections">
                <section class="developer-connection-row" aria-labelledby="github-connection-title">
                  <div class="developer-connection-mark github-mark" aria-hidden="true" title="GitHub">
                    <svg viewBox="0 0 24 24" role="img" aria-label="GitHub"><path d="M12 2.2a9.8 9.8 0 0 0-3.1 19.1c.5.1.7-.2.7-.5v-1.8c-2.8.6-3.4-1.2-3.4-1.2-.5-1.2-1.1-1.5-1.1-1.5-.9-.6.1-.6.1-.6 1 0 1.6 1 1.6 1 .9 1.6 2.4 1.1 3 .8.1-.7.4-1.1.6-1.4-2.2-.2-4.5-1.1-4.5-4.9 0-1.1.4-2 1-2.7-.1-.2-.4-1.3.1-2.7 0 0 .8-.3 2.8 1a9.4 9.4 0 0 1 5.1 0c2-1.3 2.8-1 2.8-1 .5 1.4.2 2.5.1 2.7.6.7 1 1.6 1 2.7 0 3.8-2.3 4.7-4.5 4.9.4.3.7 1 .7 1.9v2.8c0 .3.2.6.7.5A9.8 9.8 0 0 0 12 2.2Z"/></svg>
                  </div>
                  <div class="developer-connection-copy">
                    <div class="developer-connection-heading" id="github-connection-title">
                      <span id="github-connection-dot" class="status-dot"></span>
                      GitHub
                    </div>
                    <div id="github-connection-detail" class="developer-connection-detail">Checking Git repository and GitHub CLI…</div>
                  </div>
                  <div class="developer-connection-actions">
                    <button id="github-connect-btn" class="settings-btn-secondary" type="button">Connect</button>
                    <button id="github-push-btn" class="settings-btn-save" type="button">Push current branch</button>
                  </div>
                </section>
                <section class="developer-connection-row" aria-labelledby="vercel-connection-title">
                  <div class="developer-connection-mark vercel-mark" aria-hidden="true" title="Vercel">
                    <svg viewBox="0 0 24 24" role="img" aria-label="Vercel"><path d="M12 4 21 20H3L12 4Z"/></svg>
                  </div>
                  <div class="developer-connection-copy">
                    <div class="developer-connection-heading" id="vercel-connection-title">
                      <span id="vercel-connection-dot" class="status-dot"></span>
                      Vercel
                    </div>
                    <div id="vercel-connection-detail" class="developer-connection-detail">Checking Vercel CLI and project link…</div>
                  </div>
                  <div class="developer-connection-actions">
                    <button id="vercel-connect-btn" class="settings-btn-secondary" type="button">Connect</button>
                    <button id="vercel-preview-btn" class="settings-btn-secondary" type="button">Deploy preview</button>
                    <button id="vercel-production-btn" class="settings-btn-save" type="button">Deploy production</button>
                  </div>
                </section>
              </div>
              <div class="developer-connection-actions" style="justify-content: flex-start;">
                <button id="developer-connections-refresh-btn" class="settings-btn-secondary" type="button">Refresh status</button>
              </div>
            </div>
            <div class="settings-group settings-wide">
              <label for="developer-connection-log">Connection & deploy output</label>
              <pre id="developer-connection-log" class="developer-connection-log" tabindex="0">No GitHub or Vercel action has run yet.</pre>
            </div>
          </div>
        </div>

        <!-- Lean & Limits Tab Pane -->
        <div id="tab-limits" class="settings-tab-content">
          <div class="settings-pane-grid">
            <div class="settings-group">
              <label for="settings-lean-mode">Lean Mode Level</label>
              <select id="settings-lean-mode">
                <option value="full">Full (Enforced)</option>
                <option value="lite">Lite (Mild checks)</option>
                <option value="ultra">Ultra (Strict constraints)</option>
                <option value="off">Off (Allow exploration)</option>
              </select>
            </div>
            <div class="settings-group">
              <label for="settings-max-turns">Max Turns: <span id="max-turns-val" style="color: var(--accent); font-weight: bold;">64</span></label>
              <input type="range" id="settings-max-turns" min="1" max="150" value="64" style="margin-top: 0.25rem;">
            </div>
            <div class="settings-group">
              <label for="settings-token-budget">Token Budget Constraints</label>
              <input type="number" id="settings-token-budget" min="1" max="100000" placeholder="12000" style="width: 100%;">
            </div>
            <div class="settings-group settings-wide" style="min-height: 0;">
              <label>Web App</label>
              <button id="settings-install-app" class="settings-btn-secondary" type="button" style="align-self: flex-start;">Install Web App</button>
              <p id="settings-install-status" class="settings-help" style="margin-top: 0.25rem;">Install Clawie as a browser app for quick access from your dock or app launcher. We will launch an IDE soon.</p>
            </div>
          </div>
        </div>
      </div>
      <div class="modal-footer">
        <button id="settings-save-btn" class="settings-btn-save">Apply Settings</button>
      </div>
    </div>
  </div>

  <!-- New File Modal Overlay -->
  <div id="new-file-modal" class="modal-overlay" hidden>
    <div class="modal-content" style="width: min(350px, 90%);">
      <div class="modal-header">
        <h3>Create New File</h3>
        <button id="new-file-close" class="close-btn">&times;</button>
      </div>
      <div class="modal-body" style="padding: 1.25rem;">
        <div class="settings-group">
          <label for="new-filename-input">Filename</label>
          <input id="new-filename-input" placeholder="e.g. index.html, main.py" autocomplete="off" style="width: 100%;">
        </div>
      </div>
      <div class="modal-footer" style="padding: 0.75rem 1.25rem;">
        <button id="new-file-create-btn" class="settings-btn-save">Create File</button>
      </div>
    </div>
  </div>

  <div id="instance-log-modal" class="modal-overlay" hidden>
    <div class="modal-content">
      <div class="modal-header">
        <h3 id="instance-log-title">Instance Logs</h3>
        <button id="instance-log-close" class="close-btn">&times;</button>
      </div>
      <div class="log-body" id="instance-log-body">
        <div class="log-line">Select a room PC to inspect that Clawie instance.</div>
      </div>
    </div>
  <!-- Save Path Modal -->
  <div id="save-path-modal" class="modal-overlay" hidden>
    <div class="modal-content" style="width: min(400px, 95%); padding: 0; background: var(--bg-card); border: 1px solid var(--border); border-radius: var(--radius-lg); box-shadow: var(--panel-shadow); overflow: hidden;">
      <div class="modal-header" style="padding: 1.25rem; border-bottom: 1px solid var(--border); display: flex; justify-content: space-between; align-items: center;">
        <strong style="font-size: 0.9rem; display: flex; align-items: center; gap: 0.5rem; color: var(--text-primary);">📁 Save JSON Workflow</strong>
        <button style="background: none; border: none; font-size: 1.2rem; color: var(--text-muted); cursor: pointer;" id="save-path-cancel-x">&times;</button>
      </div>
      <div class="modal-body" style="padding: 1.25rem; display: flex; flex-direction: column; gap: 0.75rem;">
        <label style="font-size: 0.75rem; color: var(--text-secondary); display: block; margin-bottom: 0.25rem;">Select destination:</label>
        <select id="save-destination-select" style="width: 100%; padding: 0.6rem 0.75rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary); font-size: 0.75rem; outline: none; margin-bottom: 0.25rem;">
          <option value="workspace">Clawie Workspace</option>
          <option value="downloads">Browser Downloads</option>
        </select>
        
        <div id="save-workspace-options">
          <label style="font-size: 0.75rem; color: var(--text-secondary); display: block; margin-bottom: 0.25rem; margin-top: 0.5rem;">Destination path (relative to workspace root):</label>
          <input type="text" id="save-path-input" value="workflow.json" style="width: 100%; padding: 0.6rem 0.75rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary); font-size: 0.75rem; outline: none; transition: border-color 0.2s;">
          <div style="font-size: 0.68rem; color: var(--text-muted); line-height: 1.3; margin-top: 0.5rem;">
            Workspace Root: <code id="modal-workspace-path" style="color: var(--text-secondary); word-break: break-all;"></code>
          </div>
        </div>
      </div>
      <div class="modal-footer" style="padding: 1rem 1.25rem; background: rgba(0,0,0,0.1); border-top: 1px solid var(--border); display: flex; justify-content: flex-end; gap: 0.75rem;">
        <button type="button" id="save-path-cancel" class="settings-btn-secondary" style="padding: 0.4rem 1rem; font-size: 0.75rem; cursor: pointer; transition: all 0.2s;">Cancel</button>
        <button type="button" id="save-path-confirm" class="settings-btn-save" style="padding: 0.4rem 1rem; font-size: 0.75rem; cursor: pointer; transition: all 0.2s;">Save</button>
      </div>
    </div>
  </div>

  <script>
    const status = document.querySelector('#status');
    const fileList = document.querySelector('#file-list');
    const locationPreset = document.querySelector('#location-preset');
    const locationPath = document.querySelector('#location-path');
    const currentFolder = document.querySelector('#current-folder').querySelector('span');
    const chatMessages = document.querySelector('#chat-messages');
    const chatInput = document.querySelector('#chat-input');
    const chatSend = document.querySelector('#chat-send');
    const composerMascot = document.querySelector('#composer-mascot');
    const mascotSceneSelect = document.querySelector('#mascot-scene-select');
    const mascotScenes = ['idle', 'cap', 'reading', 'football', 'coding'];
    let webChatSessionId = sessionStorage.getItem('clawie-web-chat-session') || '';
    const fileSearch = document.querySelector('#file-search');
    const codeWorkspaceSplit = document.querySelector('#code-workspace-split');
    const codeViewTab = document.querySelector('#code-view-tab');
    const instanceViewTab = document.querySelector('#instance-view-tab');
    const automationsViewTab = document.querySelector('#automations-view-tab');
    const workspaceContentWrap = document.querySelector('.workspace-content-wrap');
    const instancePage = document.querySelector('#instance-page');
    const automationsPage = document.querySelector('#automations-page');
    const instanceFolder = document.querySelector('#instance-folder');
    const instanceFile = document.querySelector('#instance-file');
    const instanceModel = document.querySelector('#instance-model');
    const instanceUsage = document.querySelector('#instance-usage');
    const instanceCount = document.querySelector('#instance-count');
    const instanceRefresh = document.querySelector('#instance-refresh');
    const processList = document.querySelector('#process-list');
    const instanceRoomGrid = document.querySelector('#instance-room-grid');
    const instanceZoomIn = document.querySelector('#instance-zoom-in');
    const instanceZoomOut = document.querySelector('#instance-zoom-out');
    const instanceLogModal = document.querySelector('#instance-log-modal');
    const instanceLogClose = document.querySelector('#instance-log-close');
    const instanceLogTitle = document.querySelector('#instance-log-title');
    const instanceLogBody = document.querySelector('#instance-log-body');
    const agentContextMenu = document.querySelector('#agent-context-menu');

    const editorDiffBtn = document.querySelector('#editor-diff-btn');
    const diffContainer = document.querySelector('#diff-container');
    const diffLeft = document.querySelector('#diff-left');
    const diffRight = document.querySelector('#diff-right');

    let activeFileName = null;
    let originalCode = '';
    let improvementsCode = '';
    let logWebSocket = null;
    let selectedAgentContext = null;

    let totalInputTokens = 0;
    let totalOutputTokens = 0;
    let totalCost = 0.0;
    let workspaceFileCount = 0;
    let codingTurnCount = 0;
    let selectedModel = localStorage.getItem('clawie-model-setting') || 'gemini-1.5-pro';
    let discoveredProviderModels = [];
    const providerModelCatalogs = {};
    let configuredProviderKeys = { openrouter: false, nous: false };
    const maxTokensLimit = 12000;
    let knownInstanceRooms = loadKnownInstanceRooms();
    let instanceZoom = Number(localStorage.getItem('clawie-instance-zoom') || '1');
    const minInstanceZoom = 0.7;
    const maxInstanceZoom = 1.6;
    const instanceZoomStep = 0.1;

    const statusStates = new Set(['idle', 'busy', 'thinking', 'uploading', 'listening', 'saved', 'unsaved', 'error']);

    function updateCodeHome() {
      const totalUsed = totalInputTokens + totalOutputTokens;
      const values = {
        'home-files': workspaceFileCount.toLocaleString(),
        'home-tokens': totalUsed.toLocaleString(),
        'home-cost': `$${totalCost.toFixed(4)}`,
        'home-turns': codingTurnCount.toLocaleString(),
        'home-file': activeFileName || 'No file open',
        'home-model': typeof selectedModel !== 'undefined' ? shortModelLabel(selectedModel) : 'model',
        'home-workspace': locationPath?.value || 'Choose a workspace'
      };
      Object.entries(values).forEach(([id, value]) => {
        const element = document.getElementById(id);
        if (element) element.textContent = value;
      });

      const activity = document.getElementById('coding-activity');
      if (activity) {
        const activeCells = Math.min(codingTurnCount * 2, 96);
        activity.replaceChildren();
        for (let index = 0; index < 96; index++) {
          const cell = document.createElement('span');
          const distance = 96 - index;
          if (distance <= activeCells) cell.className = distance <= Math.max(1, codingTurnCount) ? 'hot' : 'warm';
          activity.append(cell);
        }
      }
    }

    function setStatus(message, state = 'idle') {
      const nextState = statusStates.has(state) ? state : 'idle';
      status.textContent = message;
      status.className = 'status-pill ' + nextState;
      if (typeof updateCodeContextStrip === 'function') updateCodeContextStrip();
      updateCodeHome();
      syncInstancePanel();
    }

    function syncInstancePanel() {
      const modelSetting = document.querySelector('#settings-model');
      const totalUsed = totalInputTokens + totalOutputTokens;
      if (instanceFolder) instanceFolder.textContent = locationPath.value || 'Choose a save location';
      if (instanceFile) instanceFile.textContent = activeFileName || 'No file open';
      if (instanceModel) instanceModel.textContent = modelSetting?.value || localStorage.getItem('clawie-model-setting') || 'gpt-4.1';
      if (instanceUsage) instanceUsage.textContent = `${totalUsed.toLocaleString()} tokens · $${totalCost.toFixed(4)}`;
    }

    function setWorkspaceView(view) {
      const showInstance = view === 'instance';
      const showAutomations = view === 'automations';
      const showCode = !showInstance && !showAutomations;
      workspaceContentWrap.hidden = showInstance || showAutomations;
      instancePage.hidden = !showInstance;
      automationsPage.hidden = !showAutomations;
      const ctxStrip = document.getElementById('code-context-strip');
      if (ctxStrip) ctxStrip.style.display = showCode ? 'flex' : 'none';
      codeViewTab.classList.toggle('active', !showInstance && !showAutomations);
      instanceViewTab.classList.toggle('active', showInstance);
      automationsViewTab.classList.toggle('active', showAutomations);
      localStorage.setItem('clawie-workspace-view', showAutomations ? 'automations' : showInstance ? 'instance' : 'code');
      if (showAutomations && typeof refreshWorkflowList === 'function') {
        refreshWorkflowList();
        const wid = document.getElementById('auto-workflow-id')?.value;
        if (typeof refreshRunHistory === 'function') refreshRunHistory(wid || undefined);
      }
      syncInstancePanel();
      if (showInstance) refreshInstances();
    }

    function clampInstanceZoom(value) {
      const numeric = Number(value);
      if (!Number.isFinite(numeric)) return 1;
      return Math.max(minInstanceZoom, Math.min(maxInstanceZoom, numeric));
    }

    function setInstanceZoom(nextZoom) {
      instanceZoom = clampInstanceZoom(nextZoom);
      if (instanceRoomGrid) {
        instanceRoomGrid.style.setProperty('--instance-zoom', instanceZoom.toFixed(2));
      }
      if (instanceZoomIn) instanceZoomIn.disabled = instanceZoom >= maxInstanceZoom;
      if (instanceZoomOut) instanceZoomOut.disabled = instanceZoom <= minInstanceZoom;
      localStorage.setItem('clawie-instance-zoom', instanceZoom.toFixed(2));
    }

    function escapeText(value) {
      return String(value ?? '')
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;')
        .replace(/'/g, '&#39;');
    }

    async function refreshInstances() {
      if (!processList || !instanceCount) return;
      try {
        const response = await fetch('/instances');
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Could not scan instances');
        const instances = result.instances || [];

        const rooms = updateKnownInstanceRooms(instances);
        renderInstanceRooms(rooms);
        const closedCount = rooms.filter(instance => instance.status === 'closed').length;
        instanceCount.textContent = `${instances.filter(instance => instance.status === 'running').length} running · ${closedCount} closed`;
        if (rooms.length === 0) {
          processList.innerHTML = '<div class="process-empty">No Clawie CLI instances detected yet. Start a Clawie CLI session and a room will appear here.</div>';
          return;
        }
        processList.innerHTML = rooms.map(instance => `
          <div class="process-card${instance.status === 'closed' ? ' closed' : ''}">
            <div class="process-top">
              <span class="process-kind">${escapeText(instance.kind)} · ${escapeText(instance.status || 'running')}</span>
              <span class="process-pid">PID ${escapeText(instance.pid)} · <span class="live-elapsed" data-base-seconds="${escapeText(instance.elapsed_seconds || 0)}" data-started-at="${escapeText(instance.detectedAt || Date.now())}" data-status="${escapeText(instance.status || 'running')}">${escapeText(formatElapsed(instance))}</span></span>
            </div>
            <div class="process-command">${escapeText(instance.command)}</div>
          </div>
        `).join('');
      } catch (error) {
        renderInstanceRooms(knownInstanceRooms);
        instanceCount.textContent = 'Scan failed';
        processList.innerHTML = `<div class="process-empty">${escapeText(error.message)}</div>`;
      }
    }

    function loadKnownInstanceRooms() {
      try {
        const parsed = JSON.parse(localStorage.getItem('clawie-known-instances') || '[]');
        return Array.isArray(parsed) ? parsed.filter(instance => String(instance?.pid) !== 'automation-runner' && isCliRoom(instance)) : [];
      } catch (_) {
        return [];
      }
    }

    function isCliRoom(instance) {
      if (instance && String(instance.pid) === 'automation-runner') return true;
      const kind = String(instance?.kind || '').toLowerCase();
      const command = String(instance?.command || '').toLowerCase();
      return kind !== 'webui' && !command.includes(' webui') && !command.includes(' web-ui');
    }

    function updateKnownInstanceRooms(runningInstances) {
      const now = new Date().toLocaleTimeString();
      const lastActivity = Number(localStorage.getItem('clawie-last-automation-activity') || 0);
      const isAutomationRecent = (Date.now() - lastActivity) < 3600000;

      const cleanKnownRooms = knownInstanceRooms.filter(instance => {
        if (String(instance.pid) === 'automation-runner') {
          return isAutomationRecent;
        }
        return isCliRoom(instance);
      });

      const cleanRunningInstances = runningInstances.filter(instance => {
        if (String(instance.pid) === 'automation-runner') {
          return isAutomationRecent;
        }
        return isCliRoom(instance);
      });

      const byPid = new Map(cleanKnownRooms.map(instance => [String(instance.pid), instance]));
      cleanRunningInstances.forEach(instance => {
        byPid.set(String(instance.pid), {
          ...byPid.get(String(instance.pid)),
          ...instance,
          status: instance.status || 'running',
          detectedAt: instance.detectedAt || Date.now(),
          lastSeen: now
        });
      });

      const runningPids = new Set(cleanRunningInstances.filter(instance => instance.status === 'running').map(instance => String(instance.pid)));
      knownInstanceRooms = Array.from(byPid.values()).map(instance => {
        if (String(instance.pid) === 'automation-runner') {
          return instance;
        }
        return runningPids.has(String(instance.pid))
          ? instance
          : { ...instance, status: 'closed' };
      }).filter(instance => {
        if (String(instance.pid) === 'automation-runner') {
          return isAutomationRecent;
        }
        return true;
      });

      localStorage.setItem('clawie-known-instances', JSON.stringify(knownInstanceRooms.slice(-24)));
      return knownInstanceRooms;
    }

    function renderInstanceRooms(instances) {
      if (!instanceRoomGrid) return;
      const rooms = instances;
      if (rooms.length === 0) {
        instanceRoomGrid.innerHTML = `
          <article class="instance-room closed">
            <div class="instance-room-title">
              <span>No CLI instance yet</span>
              <small>closed</small>
            </div>
            <div class="bookshelf" style="left: 18px; top: 52px; width: 98px;"></div>
            <div class="desk" style="left: 34px; bottom: 28px; width: 112px;"></div>
            <div class="monitor instance-monitor" data-status="empty" data-kind="No CLI instance" style="left: 70px; bottom: 72px;"></div>
            <div class="server-rack" style="right: 22px; top: 58px; transform: scale(0.82); transform-origin: top right;"></div>
            <div class="plant" style="right: 28px; bottom: 22px;"></div>
            <div class="status-beacon" style="right: 34px; top: 36px;"></div>
          </article>
        `;
        return;
      }
      const colors = ['red', 'gold', 'blue', 'violet', 'green'];
      instanceRoomGrid.innerHTML = rooms.map((instance, index) => {
        const color = colors[index % colors.length];
        const status = instance.status || 'running';
        const isAutomation = instance.pid === 'automation-runner';
        const showTaskBoxes = status === 'running' && (isAutomation ? true : instance.active === true);
        const roomName = isAutomation ? 'Automation Flow' : `${instance.kind || 'Clawie'} ${instance.pid || ''}`;
        const agentName = isAutomation ? 'Automation' : (status === 'closed' ? 'Closed' : (instance.kind || 'CLI').replace(/\s+/g, ''));
        const safeId = String(instance.pid ?? index).replace(/[^a-zA-Z0-9_-]/g, '-');
        return `
          <article class="instance-room ${status === 'closed' ? 'closed' : ''}">
            <div class="instance-room-title">
              <span>${escapeText(roomName)}</span>
              <small><span class="live-elapsed" data-base-seconds="${escapeText(instance.elapsed_seconds || 0)}" data-started-at="${escapeText(instance.detectedAt || Date.now())}" data-status="${escapeText(status)}">${escapeText(formatElapsed(instance))}</span></small>
            </div>
            <div class="bookshelf" style="left: 18px; top: 52px; width: 98px;"></div>
            <div class="desk" style="left: 34px; bottom: 28px; width: 112px;"></div>
            <div class="monitor instance-monitor" data-pid="${escapeText(instance.pid || '')}" data-kind="${escapeText(instance.kind || 'Clawie CLI')}" data-status="${escapeText(status)}" data-command="${escapeText(instance.command || '')}" data-last-seen="${escapeText(instance.lastSeen || '')}" style="left: 70px; bottom: 72px;"></div>
            <div class="server-rack" style="right: 22px; top: 58px; transform: scale(0.82); transform-origin: top right;"></div>
            <div class="plant" style="right: 28px; bottom: 22px;"></div>
            <div class="status-beacon" style="right: 34px; top: 36px;"></div>
            <div class="agent ${isAutomation ? 'green' : color} robot-agent draggable-agent" data-agent-id="instance-${safeId}" data-name="${escapeText(agentName)}" data-pid="${escapeText(instance.pid || '')}" data-kind="${escapeText(instance.kind || 'Clawie CLI')}" data-status="${escapeText(status)}" style="left: 88px; top: 130px;"></div>
            ${showTaskBoxes ? `
              <div class="task-box" style="left: 132px; top: 118px;"></div>
              <div class="task-box two" style="left: 158px; top: 138px;"></div>
              <div class="task-box three" style="left: 126px; top: 162px;"></div>
            ` : ''}
          </article>
        `;
      }).join('');
      initializeAgentDragging();
    }

    async function openInstanceLog(pid, kind, statusOverride = null) {
      if (logWebSocket) {
        logWebSocket.close();
        logWebSocket = null;
      }
      instanceLogTitle.textContent = `${kind || 'Clawie Instance'} Logs`;
      instanceLogModal.hidden = false;

      if (pid === 'automation-runner') {
        instanceLogBody.innerHTML = '';
        const logs = JSON.parse(localStorage.getItem('clawie-automation-logs') || '[]');
        if (logs.length === 0) {
          instanceLogBody.innerHTML = '<div class="log-line">No recent automation activity logged in the last 1 hour.</div>';
        } else {
          logs.forEach(log => {
            const timeString = new Date(log.timestamp).toLocaleTimeString();
            const logLineDiv = document.createElement('div');
            logLineDiv.className = 'log-line';
            logLineDiv.innerHTML = `<span style="color: var(--text-muted); font-size: 0.65rem;">[${timeString}]</span> <strong style="color: #10b981;">*</strong> ${escapeText(log.message)}`;
            instanceLogBody.appendChild(logLineDiv);
          });
        }
        instanceLogBody.scrollTop = instanceLogBody.scrollHeight;
        return;
      }

      const monitor = document.querySelector(`.instance-monitor[data-pid="${CSS.escape(String(pid || ''))}"]`);
      const monitorStatus = statusOverride || monitor?.dataset.status;
      if (monitorStatus === 'empty') {
        instanceLogBody.innerHTML = `
          <div class="log-line"><strong>No CLI instance:</strong> WebUI is not counted as an instance.</div>
          <div class="log-line"><strong>Action:</strong> start a Clawie CLI session and a room will appear here.</div>
        `;
        return;
      }
      if (monitorStatus === 'closed') {
        instanceLogBody.innerHTML = `
          <div class="log-line"><strong>Closed:</strong> this Clawie CLI process is no longer running.</div>
          <div class="log-line"><strong>Last seen:</strong> ${escapeText(monitor?.dataset.lastSeen || 'unknown')}</div>
          <div class="log-line"><strong>Last command:</strong> ${escapeText(monitor?.dataset.command || 'unknown')}</div>
        `;
        return;
      }
      if (!pid) {
        instanceLogBody.innerHTML = '<div class="log-line"><strong>Missing PID:</strong> this room is not attached to a process.</div>';
        return;
      }

      instanceLogBody.innerHTML = '<div class="log-line">Connecting to live log stream...</div>';
      try {
        const wsProtocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
        const wsUrl = `${wsProtocol}//${window.location.host}/ws-log?pid=${encodeURIComponent(pid)}`;
        logWebSocket = new WebSocket(wsUrl);

        logWebSocket.onopen = () => {
          instanceLogBody.innerHTML = '<div class="log-line" style="color: var(--ok);"><strong>Connected:</strong> Log stream active.</div>';
        };

        logWebSocket.onmessage = (event) => {
          const line = event.data;
          const logLineDiv = document.createElement('div');
          logLineDiv.className = 'log-line';
          logLineDiv.innerHTML = `<strong>*</strong> ${escapeText(line)}`;
          instanceLogBody.appendChild(logLineDiv);
          instanceLogBody.scrollTop = instanceLogBody.scrollHeight;
        };

        logWebSocket.onerror = (error) => {
          console.error("WebSocket error:", error);
          instanceLogBody.innerHTML = '<div class="log-line" style="color: var(--error);"><strong>Error:</strong> WebSocket connection error.</div>';
        };

        logWebSocket.onclose = () => {
          const closeDiv = document.createElement('div');
          closeDiv.className = 'log-line';
          closeDiv.innerHTML = '<strong>Disconnected:</strong> Log stream closed.';
          instanceLogBody.appendChild(closeDiv);
        };
      } catch (error) {
        instanceLogBody.innerHTML = `<div class="log-line"><strong>Error:</strong> ${escapeText(error.message)}</div>`;
      }
    }

    function formatSeconds(totalSeconds) {
      const safeSeconds = Math.max(0, Math.floor(Number(totalSeconds) || 0));
      const days = Math.floor(safeSeconds / 86400);
      const hours = Math.floor((safeSeconds % 86400) / 3600);
      const minutes = Math.floor((safeSeconds % 3600) / 60);
      const seconds = safeSeconds % 60;
      const two = value => String(value).padStart(2, '0');
      if (days > 0) return `${days}d ${two(hours)}:${two(minutes)}:${two(seconds)}`;
      if (hours > 0) return `${two(hours)}:${two(minutes)}:${two(seconds)}`;
      return `${two(minutes)}:${two(seconds)}`;
    }

    function formatElapsed(instance) {
      if ((instance.status || 'running') === 'closed') return 'closed';
      return formatSeconds(Number(instance.elapsed_seconds || 0));
    }

    function currentElapsedSeconds(element) {
      const baseSeconds = Number(element.dataset.baseSeconds || 0);
      const startedAt = Number(element.dataset.startedAt || Date.now());
      const status = element.dataset.status || 'running';
      if (status === 'closed') return baseSeconds;
      return baseSeconds + Math.floor((Date.now() - startedAt) / 1000);
    }

    function tickElapsedTimers() {
      document.querySelectorAll('.live-elapsed').forEach(element => {
        if (element.dataset.status === 'closed') {
          element.textContent = 'closed';
          return;
        }
        element.textContent = formatSeconds(currentElapsedSeconds(element));
      });
    }

    function openAgentContextMenu(agent, event) {
      event.preventDefault();
      selectedAgentContext = {
        pid: agent.dataset.pid,
        kind: agent.dataset.kind,
        status: agent.dataset.status
      };
      agentContextMenu.hidden = false;
      const menuWidth = 200;
      const menuHeight = 152;
      agentContextMenu.style.left = Math.min(event.clientX, window.innerWidth - menuWidth - 8) + 'px';
      agentContextMenu.style.top = Math.min(event.clientY, window.innerHeight - menuHeight - 8) + 'px';
    }

    function closeAgentContextMenu() {
      agentContextMenu.hidden = true;
      selectedAgentContext = null;
    }

    async function terminateSelectedInstance() {
      if (!selectedAgentContext?.pid || selectedAgentContext.status === 'closed') {
        setStatus('No running CLI instance selected', 'error');
        return;
      }
      const confirmed = window.confirm(`Terminate Clawie CLI PID ${selectedAgentContext.pid}?`);
      if (!confirmed) return;
      try {
        setStatus('Terminating CLI PID ' + selectedAgentContext.pid + '...', 'busy');
        const response = await fetch('/instance-action', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({ pid: Number(selectedAgentContext.pid), action: 'terminate' })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Terminate failed');
        setStatus('Terminate signal sent to PID ' + selectedAgentContext.pid, 'saved');
        await refreshInstances();
      } catch (error) {
        setStatus(error.message, 'error');
      }
    }

    function initializeAgentDragging() {
      const pixelMap = document.querySelector('.pixel-map');
      const agents = Array.from(document.querySelectorAll('.draggable-agent'));
      if (!pixelMap || agents.length === 0) return;

      agents.forEach(agent => {
        if (agent.dataset.dragReady === 'true') return;
        agent.dataset.dragReady = 'true';
        agent.addEventListener('contextmenu', event => openAgentContextMenu(agent, event));
        const saved = localStorage.getItem('clawie-agent-pos-' + agent.dataset.agentId);
        if (saved) {
          try {
            const position = JSON.parse(saved);
            if (Number.isFinite(position.left) && Number.isFinite(position.top)) {
              agent.style.left = position.left + 'px';
              agent.style.top = position.top + 'px';
              agent.style.right = 'auto';
              agent.style.bottom = 'auto';
            }
          } catch (_) {}
        }

        agent.addEventListener('pointerdown', event => {
          event.preventDefault();
          agent.setPointerCapture(event.pointerId);
          const dragBounds = agent.closest('.instance-room') || pixelMap;
          const boundsRect = dragBounds.getBoundingClientRect();
          const agentRect = agent.getBoundingClientRect();
          const offsetX = event.clientX - agentRect.left;
          const offsetY = event.clientY - agentRect.top;
          agent.classList.add('dragging');
          agent.style.right = 'auto';
          agent.style.bottom = 'auto';

          const moveAgent = moveEvent => {
            const zoomScale = boundsRect.width > 0 && dragBounds.offsetWidth > 0
              ? boundsRect.width / dragBounds.offsetWidth
              : 1;
            const maxLeft = dragBounds.clientWidth - agent.offsetWidth - 4;
            const maxTop = dragBounds.clientHeight - agent.offsetHeight - 4;
            const nextLeft = Math.max(4, Math.min(maxLeft, (moveEvent.clientX - boundsRect.left - offsetX) / zoomScale));
            const nextTop = Math.max(36, Math.min(maxTop, (moveEvent.clientY - boundsRect.top - offsetY) / zoomScale));
            const snappedLeft = Math.round(nextLeft / 4) * 4;
            const snappedTop = Math.round(nextTop / 4) * 4;
            agent.style.left = snappedLeft + 'px';
            agent.style.top = snappedTop + 'px';
          };

          const stopDrag = () => {
            agent.classList.remove('dragging');
            localStorage.setItem('clawie-agent-pos-' + agent.dataset.agentId, JSON.stringify({
              left: parseInt(agent.style.left, 10) || 0,
              top: parseInt(agent.style.top, 10) || 0
            }));
            agent.removeEventListener('pointermove', moveAgent);
            agent.removeEventListener('pointerup', stopDrag);
            agent.removeEventListener('pointercancel', stopDrag);
          };

          agent.addEventListener('pointermove', moveAgent);
          agent.addEventListener('pointerup', stopDrag);
          agent.addEventListener('pointercancel', stopDrag);
        });
      });
    }

    function updateUsageDisplay(inputTokens = 0, outputTokens = 0, cost = 0.0) {
      totalInputTokens += inputTokens;
      totalOutputTokens += outputTokens;
      totalCost += cost;
      const totalUsed = totalInputTokens + totalOutputTokens;
      
      const usageText = document.querySelector('#usage-text');
      const usageBarFill = document.querySelector('#usage-bar-fill');
      const costText = document.querySelector('#cost-text');
      const usageContainer = document.querySelector('#usage-container');
      
      if (usageText && usageBarFill) {
        usageText.textContent = `${totalUsed.toLocaleString()} / ${maxTokensLimit.toLocaleString()}`;
        
        const pct = Math.min((totalUsed / maxTokensLimit) * 100, 100);
        usageBarFill.style.width = `${pct}%`;
        
        if (pct < 50) {
          usageBarFill.style.background = 'var(--ok)';
        } else if (pct < 80) {
          usageBarFill.style.background = 'var(--warn)';
        } else {
          usageBarFill.style.background = 'var(--accent)';
        }
      }

      if (costText) {
        costText.textContent = `$${totalCost.toFixed(4)}`;
      }
      if (usageContainer && totalUsed > 0) {
        usageContainer.style.display = 'flex';
      }
      updateCodeContextStrip();
      updateCodeHome();
      syncInstancePanel();
    }

    function updateCodeContextStrip() {
      const modelEl = document.getElementById('ctx-model');
      const fileEl = document.getElementById('ctx-file');
      const costEl = document.getElementById('ctx-cost');
      const statusEl = document.getElementById('ctx-status');
      const chip = document.getElementById('composer-model-chip');
      if (modelEl) modelEl.textContent = (typeof selectedModel !== 'undefined' && selectedModel) ? selectedModel : 'model';
      if (chip) chip.textContent = shortModelLabel(typeof selectedModel !== 'undefined' ? selectedModel : 'model');
      if (fileEl) fileEl.textContent = activeFileName || 'no file';
      if (costEl) costEl.textContent = `$${totalCost.toFixed(4)}`;
      if (statusEl) {
        const pill = document.getElementById('status');
        const text = (pill && pill.textContent) || 'Ready';
        const lower = text.toLowerCase();
        if (lower.includes('error') || lower.includes('fail')) {
          statusEl.textContent = '● ' + text;
          statusEl.style.color = '#f87171';
        } else if (lower.includes('think') || lower.includes('run') || lower.includes('busy') || lower.includes('sav') || lower.includes('open')) {
          statusEl.textContent = '● ' + text;
          statusEl.style.color = 'var(--accent)';
        } else {
          statusEl.textContent = '● ' + text;
          statusEl.style.color = 'var(--ok)';
        }
      }
    }

    function shortModelLabel(model) {
      const m = String(model || 'model');
      if (m.length <= 18) return m;
      return m.replace(/^claude-/, '').replace(/^gpt-/, 'gpt-').slice(0, 16) + '…';
    }

    function formatMarkdown(text) {
      if (!text) return '';
      let html = text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
      // Tool-style lines → chips
      html = html.replace(/(^|\n)(?:▸|→)\s*([^\n]+)/g, (m, pre, body) => `${pre}<span class="tool-chip">${body.trim()}</span>`);
      html = html.replace(/```([\s\S]*?)```/g, (match, codeBlock) => {
        const lines = codeBlock.split('\n');
        let lang = 'code', code = codeBlock;
        if (lines[0] && lines[0].trim().length < 15 && !lines[0].includes(' ') && !lines[0].includes('\n')) {
          lang = lines[0].trim() || 'code';
          code = lines.slice(1).join('\n');
        }
        const cleanCode = code.replace(/^\n+/, '').replace(/\n+$/, '');
        const lineCount = cleanCode ? cleanCode.split('\n').length : 0;
        const escapedCode = btoa(unescape(encodeURIComponent(cleanCode)));
        
        return `<pre class="code-block">
          <div class="code-header" style="display: flex; justify-content: space-between; align-items: center;">
            <span>${lang}<span class="code-line-count">${lineCount ? '· ' + lineCount + ' lines' : ''}</span></span>
            <div style="display: flex; gap: 0.5rem;">
              <button class="code-action-btn copy-btn" onclick="copyCodeBlock(this, '${escapedCode}')" style="background: transparent; border: none; color: var(--text-muted); font-size: 0.65rem; cursor: pointer; display: flex; align-items: center; gap: 0.25rem;">
                Copy
              </button>
              <button class="code-action-btn apply-btn" onclick="applyToEditor(this, '${escapedCode}')" style="background: transparent; border: none; color: var(--text-muted); font-size: 0.65rem; cursor: pointer; display: flex; align-items: center; gap: 0.25rem;">
                Apply
              </button>
            </div>
          </div>
          <code>${cleanCode}</code>
        </pre>`;
      });
      html = html.replace(/`([^`]+)`/g, '<code>$1</code>');
      html = html.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
      // Vertical bullet stacks
      html = html.replace(/(?:^|\n)(?:[-*•]\s+.+(?:\n[-*•]\s+.+)*)/g, (block) => {
        const items = block.trim().split('\n').map(line => line.replace(/^[-*•]\s+/, '').trim()).filter(Boolean);
        if (!items.length) return block;
        return '<ul class="md-stack">' + items.map(i => `<li>${i}</li>`).join('') + '</ul>';
      });
      // Paragraphs from remaining double newlines
      html = html.split(/\n{2,}/).map(chunk => {
        if (chunk.includes('code-block') || chunk.includes('md-stack') || chunk.includes('tool-chip')) return chunk;
        return '<p>' + chunk.replace(/\n/g, '<br>') + '</p>';
      }).join('');
      return html;
    }

    function appendChatMessage(role, text, meta = null) {
      if (role === 'user') {
        codingTurnCount += 1;
        codeWorkspaceSplit?.classList.add('engaged');
        updateCodeHome();
      }
      const message = document.createElement('div');
      message.className = 'message ' + role + (text === 'Thinking...' ? ' thinking' : '');
      const label = document.createElement('span');
      label.className = 'message-label';
      label.textContent = role === 'user' ? 'You' : 'Clawie';
      message.append(label);
      const content = document.createElement('div');
      content.className = 'message-body';
      if (text === 'Thinking...') {
        content.innerHTML = '<span class="thinking-dots">Thinking</span>';
      } else {
        content.innerHTML = formatMarkdown(text);
      }
      message.append(content);
      if (meta) {
        const metaEl = document.createElement('div');
        metaEl.className = 'message-meta';
        metaEl.textContent = meta;
        message.append(metaEl);
      }
      chatMessages.append(message);
      chatMessages.scrollTop = chatMessages.scrollHeight;
      return message;
    }

    function renderClarificationCard(data) {
      const card = document.createElement('div');
      card.className = 'clarification-card';
      const kicker = document.createElement('div');
      kicker.className = 'clarification-kicker';
      kicker.textContent = data.kind === 'test_offer' ? 'Modification ready' : 'Clawie needs one choice';
      const question = document.createElement('div');
      question.className = 'clarification-question';
      question.textContent = data.question || 'Which direction should I take?';
      const options = document.createElement('div');
      options.className = 'clarification-options';
      const buttons = [];
      const submitAnswer = answer => {
        const clean = String(answer || '').trim();
        if (!clean || card.dataset.answered) return;
        card.dataset.answered = '1';
        card.querySelectorAll('button, input').forEach(control => { control.disabled = true; });
        if (data.kind === 'test_offer' && clean === 'Skip for now') {
          appendChatMessage('user', clean);
          setStatus('Ready · tests skipped', 'saved');
          return;
        }
        if (data.kind === 'test_offer') {
          sendChatMessage(`Test the code modification from the previous turn. Testing choice: ${clean}`, clean);
          return;
        }
        const continuation = [
          'Continue the original task using this clarification.',
          `Original task: ${data.original_message || ''}`,
          `Clarification question: ${data.question || ''}`,
          `My answer: ${clean}`
        ].join('\n');
        sendChatMessage(continuation, clean);
      };
      (Array.isArray(data.options) ? data.options : []).forEach((option, index) => {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'clarification-option';
        const number = document.createElement('span');
        number.className = 'clarification-index';
        number.textContent = String(index + 1);
        const label = document.createElement('span');
        label.textContent = option;
        button.append(number, label);
        button.addEventListener('click', () => submitAnswer(option));
        button.addEventListener('focus', () => {
          buttons.forEach(item => item.classList.toggle('is-selected', item === button));
        });
        button.addEventListener('keydown', event => {
          if (!['ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight'].includes(event.key)) return;
          event.preventDefault();
          const delta = ['ArrowDown', 'ArrowRight'].includes(event.key) ? 1 : -1;
          buttons[(index + delta + buttons.length) % buttons.length]?.focus();
        });
        buttons.push(button);
        options.append(button);
      });
      const custom = document.createElement('div');
      custom.className = 'clarification-custom';
      const input = document.createElement('input');
      input.type = 'text';
      input.placeholder = 'Type a different answer…';
      input.setAttribute('aria-label', 'Type a custom clarification answer');
      const submit = document.createElement('button');
      submit.type = 'button';
      submit.className = 'clarification-submit';
      submit.textContent = 'Use';
      submit.addEventListener('click', () => submitAnswer(input.value));
      input.addEventListener('keydown', event => {
        if (event.key === 'Enter') {
          event.preventDefault();
          submitAnswer(input.value);
        }
      });
      custom.append(input, submit);
      const hint = document.createElement('div');
      hint.className = 'clarification-hint';
      hint.textContent = '↑↓ select · Enter confirm · or type your answer';
      card.append(kicker, question, options, custom, hint);
      requestAnimationFrame(() => buttons[0]?.focus());
      return card;
    }

    function appendTestOffer() {
      const message = appendChatMessage('clawie', '');
      const body = message.querySelector('.message-body');
      body.replaceChildren(renderClarificationCard({
        kind: 'test_offer',
        question: 'Do you want me to test this modification now?',
        options: ['Run recommended tests', 'Run the full test suite', 'Skip for now'],
        allow_custom: true
      }));
      const meta = message.querySelector('.message-meta');
      if (meta) meta.textContent = 'waiting for your testing choice';
    }

    function appendCompactSuggestion(contextTokens, contextWindow) {
      const message = appendChatMessage('clawie', '');
      const body = message.querySelector('.message-body');
      const card = document.createElement('div');
      card.className = 'context-compact-card';
      const copy = document.createElement('div');
      copy.className = 'context-compact-copy';
      const title = document.createElement('strong');
      title.textContent = 'Context is nearly full';
      const detail = document.createElement('span');
      const percent = contextWindow ? Math.min(100, Math.round((contextTokens / contextWindow) * 100)) : 80;
      detail.textContent = `${percent}% used · summarize older chat and keep working here`;
      const action = document.createElement('button');
      action.type = 'button';
      action.className = 'context-compact-action';
      action.textContent = '/compact';
      action.title = 'Compact this chat and continue in the same session';
      action.addEventListener('click', () => sendChatMessage('/compact'));
      copy.append(title, detail);
      card.append(copy, action);
      body.replaceChildren(card);
    }

    let chatAbort = null;
    function setChatBusy(busy) {
      chatSend.dataset.busy = busy ? '1' : '';
      chatSend.title = busy ? 'Stop generation' : 'Send message';
      chatSend.setAttribute('aria-label', busy ? 'Stop generation' : 'Send message');
      composerMascot?.classList.toggle('is-working', busy);
      if (composerMascot) {
        const scene = composerMascot.dataset.scene || 'idle';
        composerMascot.title = busy ? 'Clawie is working…' : `Clawie is ${scene} · click for another scene`;
        composerMascot.setAttribute('aria-label', busy
          ? 'Clawie mascot is working.'
          : `Clawie mascot, ${scene}. Click to change scene.`);
      }
    }
    async function sendChatMessage(messageOverride = null, displayOverride = null) {
      if (chatAbort) {
        chatAbort.abort();
        return;
      }
      const text = (typeof messageOverride === 'string' ? messageOverride : chatInput.value).trim();
      if (!text) return;
      appendChatMessage('user', displayOverride || text);
      if (typeof messageOverride !== 'string') {
        chatInput.value = '';
        chatInput.style.height = 'auto';
      }
      chatAbort = new AbortController();
      setChatBusy(true);
      setStatus('Clawie is thinking...', 'thinking');
      const pending = appendChatMessage('clawie', 'Thinking...');
      try {
        const response = await fetch('/chat', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          signal: chatAbort.signal,
          body: JSON.stringify({
            message: text,
            session_id: webChatSessionId,
            provider: selectedProvider,
            model: selectedModel,
            openai_api_key: localStorage.getItem('clawie-openai-key') || '',
            anthropic_api_key: localStorage.getItem('clawie-anthropic-key') || '',
            gemini_api_key: localStorage.getItem('clawie-gemini-key') || '',
            xai_api_key: localStorage.getItem('clawie-xai-key') || '',
            kimi_api_key: localStorage.getItem('clawie-kimi-key') || '',
            openrouter_api_key: settingsOpenRouterKey?.value.trim() || '',
            nous_api_key: settingsNousKey?.value.trim() || '',
            openai_base_url: localStorage.getItem('clawie-openai-url') || '',
            gemini_base_url: localStorage.getItem('clawie-gemini-url') || '',
            xai_base_url: localStorage.getItem('clawie-xai-url') || '',
            kimi_base_url: localStorage.getItem('clawie-kimi-url') || '',
            lean_mode: selectedLeanMode,
            max_turns: selectedMaxTurns,
            token_budget: selectedTokenBudget
          })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Chat failed');
        if (result.session_id) {
          webChatSessionId = result.session_id;
          sessionStorage.setItem('clawie-web-chat-session', webChatSessionId);
        }
        const inTok = result.input_tokens || 0;
        const outTok = result.output_tokens || 0;
        let costVal = 0.0;
        if (result.estimated_cost) {
          costVal = parseFloat(result.estimated_cost.replace('$', '')) || 0.0;
        }
        pending.classList.remove('thinking');
        pending.replaceChildren();
        const label = document.createElement('span');
        label.className = 'message-label';
        label.textContent = 'Clawie';
        pending.append(label);
        const content = document.createElement('div');
        content.className = 'message-body';
        if (result.clarification && result.clarification.question) {
          content.append(renderClarificationCard(result.clarification));
        } else {
          content.innerHTML = formatMarkdown(result.reply);
        }
        pending.append(content);
        const meta = document.createElement('div');
        meta.className = 'message-meta';
        const tokBits = [];
        if (inTok || outTok) tokBits.push(`${(inTok + outTok).toLocaleString()} tokens`);
        if (costVal) tokBits.push(`$${costVal.toFixed(4)}`);
        meta.textContent = result.clarification
          ? 'waiting for your answer'
          : (tokBits.length ? tokBits.join(' · ') : 'done');
        pending.append(meta);
        updateUsageDisplay(inTok, outTok, costVal);
        setStatus(result.clarification ? 'Choose an answer to continue' : 'Ready', result.clarification ? 'idle' : 'saved');
        if (result.suggest_compact) {
          appendCompactSuggestion(result.context_tokens || 0, result.context_window || 0);
        }
        if (result.test_offer) {
          appendTestOffer();
        }
      } catch (error) {
        pending.classList.remove('thinking');
        pending.replaceChildren();
        const label = document.createElement('span');
        label.className = 'message-label';
        label.textContent = 'Clawie';
        pending.append(label);
        const content = document.createElement('div');
        content.className = 'message-body';
        if (error && error.name === 'AbortError') {
          content.textContent = 'Generation stopped.';
          pending.append(content);
          setStatus('Stopped', 'idle');
          return;
        }
        const isFetchFailure = error instanceof TypeError && /fetch/i.test(error.message);
        const displayError = isFetchFailure
          ? 'Could not reach the local Clawie server. Reload this Web UI from the latest URL printed in the terminal.'
          : error.message;
        content.innerHTML = formatMarkdown(displayError);
        const action = classifyChatError(displayError, isFetchFailure);
        if (action) {
          content.appendChild(createErrorActionPanel(action));
        }
        pending.append(content);
        setStatus(displayError, 'error');
      } finally {
        chatAbort = null;
        setChatBusy(false);
        chatInput.focus();
        chatMessages.scrollTop = chatMessages.scrollHeight;
      }
    }

    chatInput.addEventListener('input', () => {
      chatInput.style.height = 'auto';
      chatInput.style.height = Math.min(chatInput.scrollHeight, 150) + 'px';
    });
    chatInput.addEventListener('keydown', e => {
      if ((e.metaKey || e.ctrlKey) && e.key === 'Enter') {
        e.preventDefault();
        sendChatMessage();
        return;
      }
      if (e.key === 'Enter' && !e.shiftKey && !e.metaKey && !e.ctrlKey) {
        e.preventDefault();
        sendChatMessage();
      }
    });

    document.querySelector('#chat-clear-btn').addEventListener('click', () => {
      webChatSessionId = '';
      sessionStorage.removeItem('clawie-web-chat-session');
      chatMessages.innerHTML = `
        <div class="message clawie">
          <span class="message-label">Clawie</span>
          <div class="message-body">
            <p>Chat cleared. How else can I help you?</p>
          </div>
        </div>
      `;
      setStatus('Ready', 'saved');
    });

    window.copyCodeBlock = function(btn, encodedCode) {
      try {
        const code = decodeURIComponent(escape(atob(encodedCode)));
        navigator.clipboard.writeText(code);
        const originalHtml = btn.innerHTML;
        btn.innerHTML = `<svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="var(--ok)" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"></polyline></svg> <span style="color: var(--ok)">Copied!</span>`;
        setTimeout(() => { btn.innerHTML = originalHtml; }, 2000);
      } catch (e) {
        setStatus('Copy failed: ' + e.message, 'error');
      }
    };

    window.applyToEditor = function(btn, encodedCode) {
      try {
        const code = decodeURIComponent(escape(atob(encodedCode)));
        const textarea = document.querySelector('#editor-textarea');
        const placeholder = document.querySelector('#editor-placeholder');
        const lineNumbers = document.querySelector('#editor-line-numbers');
        
        let targetFile = activeFileName;
        if (!targetFile) {
          const filename = prompt('Enter a filename to load this code into (e.g. main.py):');
          if (!filename || !filename.trim()) return;
          targetFile = filename.trim();
          activeFileName = targetFile;
          codeWorkspaceSplit?.classList.add('has-open-file', 'engaged');
          updateCodeHome();
          
          document.querySelector('#editor-filename').innerHTML = `
            <span class="brand-dot" style="width: 6px; height: 6px; border-radius: 50%; background: var(--ok); box-shadow: 0 0 6px var(--ok);"></span>
            ${targetFile}
          `;
        }
        
        textarea.value = code;
        textarea.style.display = 'block';
        lineNumbers.style.display = 'block';
        placeholder.style.display = 'none';
        document.querySelector('#editor-save-btn').style.display = 'block';
        
        updateLineNumbers();
        setStatus('Loaded code into ' + targetFile + ' (unsaved)', 'unsaved');
      } catch (e) {
        setStatus('Open in editor failed: ' + e.message, 'error');
      }
    };

    window.applySuggestion = function(text) {
      if (activeFileName) {
        chatInput.value = text + ' in ' + activeFileName;
      } else {
        chatInput.value = text;
      }
      chatInput.focus();
      chatInput.style.height = 'auto';
      chatInput.style.height = Math.min(chatInput.scrollHeight, 150) + 'px';
    };

    const websiteReaderUrl = document.querySelector('#website-reader-url');
    const websiteReaderBtn = document.querySelector('#website-reader-btn');
    websiteReaderBtn?.addEventListener('click', () => {
      const url = websiteReaderUrl?.value.trim() || '';
      if (!/^https?:\/\//i.test(url)) {
        websiteReaderUrl?.focus();
        setStatus('Enter a public http(s) website URL', 'error');
        return;
      }
      applySuggestion(`Read and analyze this website, then use its relevant structure and visual language as reference: ${url}`);
      chatInput?.focus();
    });
    websiteReaderUrl?.addEventListener('keydown', (event) => {
      if (event.key === 'Enter') websiteReaderBtn?.click();
    });

    function getFileIcon(filename) {
      const ext = filename.split('.').pop().toLowerCase();
      switch(ext) {
        case 'rs':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#f97316" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5"/></svg>`;
        case 'py':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#e5c07b" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M12 2v20M17 5H9.5a3.5 3.5 0 0 0 0 7h5a3.5 3.5 0 0 1 0 7H6"/></svg>`;
        case 'js':
        case 'ts':
        case 'jsx':
        case 'tsx':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#61afef" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><circle cx="12" cy="12" r="10"></circle><path d="M8 12h8M12 8v8"/></svg>`;
        case 'html':
        case 'xml':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#98c379" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><polyline points="16 18 22 12 16 6"></polyline><polyline points="8 6 2 12 8 18"></polyline></svg>`;
        case 'css':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#c678dd" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"></path></svg>`;
        case 'json':
        case 'toml':
        case 'yaml':
        case 'yml':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#56b6c2" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path><polyline points="14 2 14 8 20 8"></polyline><line x1="16" y1="13" x2="8" y2="13"></line><line x1="16" y1="17" x2="8" y2="17"></line><line x1="10" y1="9" x2="8" y2="9"></line></svg>`;
        case 'md':
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="#abb2bf" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"></path><path d="M18.5 2.5a2.121 2.121 0 1 1 3 3L12 15l-4 1 1-4 9.5-9.5z"></path></svg>`;
        default:
          return `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round" style="flex: none;"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path><polyline points="14 2 14 8 20 8"></polyline></svg>`;
      }
    }

    async function refreshFiles() {
      try {
        const response = await fetch('/files', { method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify({directory: locationPath.value}) });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Could not load files');
        locationPath.value = result.directory;
        currentFolder.textContent = result.directory;
        workspaceFileCount = result.files.length;
        updateCodeHome();
        syncInstancePanel();
        fileList.replaceChildren();
        result.files.forEach(name => {
          const item = document.createElement('button');
          item.className = 'file';
          item.title = name;
          if (activeFileName === name) item.classList.add('active');
          const ext = (name.split('.').pop() || '').slice(0, 6);
          item.innerHTML = getFileIcon(name) + `<span style="overflow: hidden; text-overflow: ellipsis; white-space: nowrap;">${escapeText(name)}</span><span class="file-ext">${escapeText(ext)}</span>`;
          item.addEventListener('click', () => loadFile(name, item));
          fileList.append(item);
        });
      } catch (_) { fileList.textContent = 'Could not load files.'; }
    }

    fileSearch?.addEventListener('input', () => {
      const query = fileSearch.value.trim().toLowerCase();
      document.querySelectorAll('#file-list .file').forEach(item => {
        item.hidden = query.length > 0 && !item.title.toLowerCase().includes(query);
      });
    });

    const textarea = document.querySelector('#editor-textarea');
    const lineNumbers = document.querySelector('#editor-line-numbers');
    let editorBaseline = '';

    function setEditorTab(name, dirty = false) {
      const tab = document.getElementById('editor-tab');
      const tabName = document.getElementById('editor-filename');
      const tabPath = document.getElementById('editor-tab-path');
      if (!tab || !tabName) return;
      if (!name) {
        tab.classList.add('empty');
        tab.classList.remove('dirty');
        tabName.textContent = 'No file open';
        if (tabPath) tabPath.textContent = '';
        return;
      }
      tab.classList.remove('empty');
      tab.classList.toggle('dirty', !!dirty);
      const parts = String(name).split('/');
      const base = parts.pop();
      tabName.textContent = base;
      if (tabPath) tabPath.textContent = parts.length ? parts.join('/') + '/' : '';
    }

    function updateLineNumbers() {
      const lines = textarea.value.split('\n');
      const count = Math.max(lines.length, 1);
      let numbersHtml = '';
      for (let i = 1; i <= count; i++) {
        numbersHtml += i + '<br>';
      }
      lineNumbers.innerHTML = numbersHtml;
    }

    function markEditorDirty() {
      if (!activeFileName) return;
      const dirty = textarea.value !== editorBaseline;
      setEditorTab(activeFileName, dirty);
      const saveBtn = document.querySelector('#editor-save-btn');
      if (saveBtn) saveBtn.style.opacity = dirty ? '1' : '0.75';
    }

    textarea.addEventListener('input', () => {
      updateLineNumbers();
      markEditorDirty();
      updateSelectionChip();
    });
    textarea.addEventListener('scroll', () => {
      lineNumbers.scrollTop = textarea.scrollTop;
    });
    textarea.addEventListener('mouseup', updateSelectionChip);
    textarea.addEventListener('keyup', updateSelectionChip);

    function updateSelectionChip() {
      const chip = document.getElementById('chip-explain-selection');
      if (!chip || !textarea) return;
      const start = textarea.selectionStart || 0;
      const end = textarea.selectionEnd || 0;
      chip.style.display = (activeFileName && end > start) ? 'inline-flex' : 'none';
    }

    window.applySelectionSuggestion = function() {
      if (!textarea) return;
      const start = textarea.selectionStart || 0;
      const end = textarea.selectionEnd || 0;
      const selected = textarea.value.slice(start, end).trim();
      if (!selected) return;
      const snippet = selected.length > 1200 ? selected.slice(0, 1200) + '\n…' : selected;
      applySuggestion(`Explain this selection from ${activeFileName || 'the open file'}:\n\n\`\`\`\n${snippet}\n\`\`\``);
    };

    editorDiffBtn.addEventListener('click', () => {
      if (diffContainer.style.display === 'none') {
        textarea.style.display = 'none';
        lineNumbers.style.display = 'none';
        diffContainer.style.display = 'flex';
        editorDiffBtn.textContent = 'Show Editor';
        
        const currentCode = textarea.value;
        const targetCode = (improvementsCode && improvementsCode !== originalCode) ? improvementsCode : currentCode;
        const diffResult = computeLineDiff(originalCode, targetCode);
        diffLeft.innerHTML = diffResult.left;
        diffRight.innerHTML = diffResult.right;
      } else {
        diffContainer.style.display = 'none';
        textarea.style.display = 'block';
        lineNumbers.style.display = 'block';
        editorDiffBtn.textContent = 'Show Diff';
      }
    });

    function computeLineDiff(oldText, newText) {
      const oldLines = oldText.split('\n');
      const newLines = newText.split('\n');
      
      if (oldLines.length * newLines.length > 1000000) {
        const leftHtml = [];
        const rightHtml = [];
        const maxLen = Math.max(oldLines.length, newLines.length);
        for (let i = 0; i < maxLen; i++) {
          const oldLine = i < oldLines.length ? oldLines[i] : null;
          const newLine = i < newLines.length ? newLines[i] : null;
          if (oldLine === newLine) {
            const line = escapeText(oldLine);
            leftHtml.push(`<div>  ${line}</div>`);
            rightHtml.push(`<div>  ${line}</div>`);
          } else {
            if (oldLine !== null) {
              leftHtml.push(`<div style="background-color: rgba(247, 118, 142, 0.2); font-weight: 500;">- ${escapeText(oldLine)}</div>`);
            }
            if (newLine !== null) {
              rightHtml.push(`<div style="background-color: rgba(78, 172, 109, 0.2); font-weight: 500;">+ ${escapeText(newLine)}</div>`);
            }
          }
        }
        return { left: leftHtml.join(''), right: rightHtml.join('') };
      }
      
      const dp = Array(oldLines.length + 1).fill(null).map(() => Array(newLines.length + 1).fill(0));
      for (let i = 1; i <= oldLines.length; i++) {
        for (let j = 1; j <= newLines.length; j++) {
          if (oldLines[i - 1] === newLines[j - 1]) {
            dp[i][j] = dp[i - 1][j - 1] + 1;
          } else {
            dp[i][j] = Math.max(dp[i - 1][j], dp[i][j - 1]);
          }
        }
      }
      
      const leftHtml = [];
      const rightHtml = [];
      let i = oldLines.length;
      let j = newLines.length;
      
      while (i > 0 || j > 0) {
        if (i > 0 && j > 0 && oldLines[i - 1] === newLines[j - 1]) {
          const line = escapeText(oldLines[i - 1]);
          leftHtml.unshift(`<div>  ${line}</div>`);
          rightHtml.unshift(`<div>  ${line}</div>`);
          i--;
          j--;
        } else if (j > 0 && (i === 0 || dp[i][j - 1] >= dp[i - 1][j])) {
          const line = escapeText(newLines[j - 1]);
          leftHtml.unshift(`<div style="background-color: rgba(0, 0, 0, 0); min-height: 1.5em;">&nbsp;</div>`);
          rightHtml.unshift(`<div style="background-color: rgba(78, 172, 109, 0.2); font-weight: 500;">+ ${line}</div>`);
          j--;
        } else {
          const line = escapeText(oldLines[i - 1]);
          leftHtml.unshift(`<div style="background-color: rgba(247, 118, 142, 0.2); font-weight: 500;">- ${line}</div>`);
          rightHtml.unshift(`<div style="background-color: rgba(0, 0, 0, 0); min-height: 1.5em;">&nbsp;</div>`);
          i--;
        }
      }
      return { left: leftHtml.join(''), right: rightHtml.join('') };
    }

    async function loadFile(name, item) {
      setStatus('Opening ' + name + '...', 'busy');
      try {
        const response = await fetch('/load', { method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify({directory: locationPath.value, filename: name}) });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Open failed');
        
        activeFileName = name;
        codeWorkspaceSplit?.classList.add('has-open-file', 'engaged');
        originalCode = result.code;
        improvementsCode = result.improvements || '';
        editorBaseline = result.code;
        
        setEditorTab(name, false);
        document.querySelector('#editor-placeholder').style.display = 'none';
        
        textarea.value = result.code;
        textarea.style.display = 'block';
        lineNumbers.style.display = 'block';
        diffContainer.style.display = 'none';
        editorDiffBtn.style.display = 'block';
        editorDiffBtn.textContent = 'Show Diff';
        document.querySelector('#editor-save-btn').style.display = 'block';

        document.querySelectorAll('.file').forEach(f => f.classList.remove('active'));
        item.classList.add('active');
        updateLineNumbers();
        updateCodeContextStrip();
        updateCodeHome();
        syncInstancePanel();
        setStatus('Ready', 'saved');
      } catch (error) { setStatus(error.message, 'error'); }
    }

    async function saveCurrentFile() {
      if (!activeFileName) return;
      const saveBtn = document.querySelector('#editor-save-btn');
      saveBtn.disabled = true;
      setStatus('Saving ' + activeFileName + '...', 'busy');
      try {
        const response = await fetch('/save', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            directory: locationPath.value,
            filename: activeFileName,
            code: textarea.value,
            improvements: 'Manually edited in Code Viewer'
          })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Save failed');
        originalCode = textarea.value;
        editorBaseline = textarea.value;
        setEditorTab(activeFileName, false);
        setStatus('Saved ' + activeFileName, 'saved');
      } catch (error) {
        setStatus(error.message, 'error');
      } finally {
        saveBtn.disabled = false;
      }
    }

    chatSend.addEventListener('click', sendChatMessage);
    function setMascotScene(scene) {
      const nextScene = mascotScenes.includes(scene) ? scene : 'idle';
      if (!composerMascot) return;
      composerMascot.dataset.scene = nextScene;
      if (mascotSceneSelect) mascotSceneSelect.value = nextScene;
      if (!composerMascot.classList.contains('is-working')) {
        composerMascot.title = `Clawie is ${nextScene} · choose another status below`;
        composerMascot.setAttribute('aria-label', `Clawie mascot, ${nextScene}. Choose another status below.`);
      }
    }
    mascotSceneSelect?.addEventListener('change', event => setMascotScene(event.target.value));
    composerMascot?.addEventListener('click', () => {
      const current = mascotScenes.indexOf(composerMascot.dataset.scene || 'idle');
      setMascotScene(mascotScenes[(current + 1) % mascotScenes.length]);
    });
    document.querySelector('#editor-save-btn').addEventListener('click', saveCurrentFile);
    document.addEventListener('keydown', event => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 's') {
        const tag = (event.target && event.target.tagName) || '';
        if (tag === 'TEXTAREA' || tag === 'INPUT' || activeFileName) {
          event.preventDefault();
          if (activeFileName) saveCurrentFile();
        }
      }
      if (event.key === 'Escape' && chatAbort) {
        chatAbort.abort();
      }
    });
    locationPreset.addEventListener('change', () => { if (locationPreset.value) locationPath.value = locationPreset.value; });
    locationPreset.addEventListener('dblclick', () => { if (locationPreset.value) { locationPath.value = locationPreset.value; refreshFiles(); } });
    locationPath.addEventListener('change', refreshFiles);
    codeViewTab.addEventListener('click', () => setWorkspaceView('code'));
    instanceViewTab.addEventListener('click', () => setWorkspaceView('instance'));
    automationsViewTab.addEventListener('click', () => setWorkspaceView('automations'));
    instanceZoomIn.addEventListener('click', () => setInstanceZoom(instanceZoom + instanceZoomStep));
    instanceZoomOut.addEventListener('click', () => setInstanceZoom(instanceZoom - instanceZoomStep));
    instanceRefresh.addEventListener('click', refreshInstances);
    instanceRoomGrid.addEventListener('click', event => {
      const monitor = event.target.closest('.instance-monitor');
      const agent = event.target.closest('.agent');
      if (monitor) {
        openInstanceLog(monitor.dataset.pid, monitor.dataset.kind, monitor.dataset.status);
      } else if (agent) {
        openInstanceLog(agent.dataset.pid, agent.dataset.kind, agent.dataset.status);
      }
    });
    agentContextMenu.addEventListener('click', async event => {
      const action = event.target.closest('button')?.dataset.agentAction;
      if (!action || !selectedAgentContext) return;
      const context = selectedAgentContext;
      agentContextMenu.hidden = true;
      if (action === 'logs') {
        openInstanceLog(context.pid, context.kind, context.status);
      } else if (action === 'copy-pid') {
        await navigator.clipboard.writeText(context.pid || '');
        setStatus('Copied PID ' + context.pid, 'saved');
      } else if (action === 'refresh') {
        await refreshInstances();
      } else if (action === 'terminate') {
        selectedAgentContext = context;
        await terminateSelectedInstance();
      }
    });
    instanceLogClose.addEventListener('click', () => {
      instanceLogModal.hidden = true;
      if (logWebSocket) {
        logWebSocket.close();
        logWebSocket = null;
      }
    });
    window.addEventListener('click', event => {
      if (!agentContextMenu.hidden && !event.target.closest('#agent-context-menu')) {
        closeAgentContextMenu();
      }
      if (event.target === instanceLogModal) {
        instanceLogModal.hidden = true;
        if (logWebSocket) {
          logWebSocket.close();
          logWebSocket = null;
        }
      }
    });

    const chooseFolderBtn = document.querySelector('#choose-folder-btn');
    chooseFolderBtn.addEventListener('click', async () => {
      setStatus('Choosing folder...', 'busy');
      try {
        const response = await fetch('/select-directory', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'}
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Folder selection failed');
        if (result.directory) {
          locationPath.value = result.directory;
          localStorage.setItem('clawie-location', result.directory);
          await refreshFiles();
          setStatus('Folder updated: ' + result.directory, 'saved');
        } else {
          setStatus('Folder selection cancelled');
        }
      } catch (error) {
        setStatus('Failed to choose folder. Please enter the absolute path directly in the field below.', 'error');
      }
    });

    const settingsToggle = document.querySelector('#settings-toggle');
    const settingsModal = document.querySelector('#settings-modal');
    const settingsClose = document.querySelector('#settings-close');
    const settingsSaveBtn = document.querySelector('#settings-save-btn');
    const settingsAppTheme = document.querySelector('#settings-app-theme');
    const settingsModel = document.querySelector('#settings-model');
    const builtinModelOptions = Array.from(settingsModel.options).map(option => ({
      value: option.value,
      label: option.textContent
    }));
    const settingsModelSearch = document.querySelector('#settings-model-search');
    const settingsLoadModelsBtn = document.querySelector('#settings-load-models-btn');
    const settingsModelStatus = document.querySelector('#settings-model-status');
    const settingsOpenAiKey = document.querySelector('#settings-openai-key');
    const settingsAnthropicKey = document.querySelector('#settings-anthropic-key');
    const settingsGeminiKey = document.querySelector('#settings-gemini-key');
    const settingsOpenAiUrl = document.querySelector('#settings-openai-url');
    const settingsGeminiUrl = document.querySelector('#settings-gemini-url');
    const settingsXaiKey = document.querySelector('#settings-xai-key');
    const settingsXaiUrl = document.querySelector('#settings-xai-url');
    const settingsKimiKey = document.querySelector('#settings-kimi-key');
    const settingsKimiUrl = document.querySelector('#settings-kimi-url');
    const settingsOpenRouterKey = document.querySelector('#settings-openrouter-key');
    const settingsNousKey = document.querySelector('#settings-nous-key');
    const settingsOpenRouterKeyState = document.querySelector('#settings-openrouter-key-state');
    const settingsNousKeyState = document.querySelector('#settings-nous-key-state');
    const settingsInstallApp = document.querySelector('#settings-install-app');
    const settingsInstallStatus = document.querySelector('#settings-install-status');

    const settingsProvider = document.querySelector('#settings-provider');
    const settingsLeanMode = document.querySelector('#settings-lean-mode');
    const settingsMaxTurns = document.querySelector('#settings-max-turns');
    const maxTurnsVal = document.querySelector('#max-turns-val');
    const settingsTokenBudget = document.querySelector('#settings-token-budget');
    const settingsTestConnBtn = document.querySelector('#settings-test-conn-btn');
    const settingsConnStatusContainer = document.querySelector('#settings-conn-status-container');
    const settingsConnStatusText = document.querySelector('#settings-conn-status-text');
    const terminalConnection = document.querySelector('#terminal-connection');
    const terminalConnectionDetail = document.querySelector('#terminal-connection-detail');
    const terminalConnectionTestBtn = document.querySelector('#terminal-connection-test-btn');
    const developerConnectionWorkspace = document.querySelector('#developer-connection-workspace');
    const developerConnectionLog = document.querySelector('#developer-connection-log');
    const developerConnectionsRefreshBtn = document.querySelector('#developer-connections-refresh-btn');
    const githubConnectionDot = document.querySelector('#github-connection-dot');
    const githubConnectionDetail = document.querySelector('#github-connection-detail');
    const githubConnectBtn = document.querySelector('#github-connect-btn');
    const githubPushBtn = document.querySelector('#github-push-btn');
    const vercelConnectionDot = document.querySelector('#vercel-connection-dot');
    const vercelConnectionDetail = document.querySelector('#vercel-connection-detail');
    const vercelConnectBtn = document.querySelector('#vercel-connect-btn');
    const vercelPreviewBtn = document.querySelector('#vercel-preview-btn');
    const vercelProductionBtn = document.querySelector('#vercel-production-btn');

    const settingsFontUi = document.querySelector('#settings-font-ui');
    const settingsFontCode = document.querySelector('#settings-font-code');
    const settingsLayoutDensity = document.querySelector('#settings-layout-density');
    const settingsSidebarLayout = document.querySelector('#settings-sidebar-layout');
    const settingsLeftSidebarContent = document.querySelector('#settings-left-sidebar-content');
    const customSidebarSettings = document.querySelector('#custom-sidebar-settings');
    const customSidebarTitle = document.querySelector('#custom-sidebar-title');
    const customSidebarBody = document.querySelector('#custom-sidebar-body');
    const customSidebarAdd = document.querySelector('#custom-sidebar-add');
    const customSidebarItems = document.querySelector('#custom-sidebar-items');
    const settingsCustomAccentToggle = document.querySelector('#settings-custom-accent-toggle');
    const settingsCustomAccentColor = document.querySelector('#settings-custom-accent-color');
    const settingsAmbientGlow = document.querySelector('#settings-ambient-glow');
    const settingsTerminalGlow = document.querySelector('#settings-terminal-glow');
    const settingsStatusPulsate = document.querySelector('#settings-status-pulsate');

    const themes = {
      orange: { rgb: '249, 115, 22', hover: '#ea580c' },
      blue: { rgb: '37, 99, 235', hover: '#1d4ed8' },
      purple: { rgb: '139, 92, 246', hover: '#7c3aed' },
      green: { rgb: '16, 185, 129', hover: '#059669' }
    };

    const referenceLayoutVersion = '2026-10-code-home-v1';
    const migratedReferenceLayout = localStorage.getItem('clawie-layout-version') !== referenceLayoutVersion;
    if (migratedReferenceLayout) {
      localStorage.setItem('clawie-layout-version', referenceLayoutVersion);
      localStorage.setItem('clawie-left-sidebar', 'files');
      localStorage.setItem('clawie-files-collapsed', 'false');
      localStorage.setItem('clawie-folders-collapsed', 'true');
      localStorage.setItem('clawie-sidebar-layout', 'expanded');
    }

    let selectedTheme = localStorage.getItem('clawie-theme') || 'orange';
    let selectedAppTheme = localStorage.getItem('clawie-app-theme') || 'dark';
    let selectedProvider = localStorage.getItem('clawie-provider') || 'gemini';
    let selectedLeanMode = localStorage.getItem('clawie-lean-mode') || 'full';
    let selectedMaxTurns = parseInt(localStorage.getItem('clawie-max-turns') || '64', 10);
    let selectedTokenBudget = parseInt(localStorage.getItem('clawie-token-budget') || '12000', 10);

    let selectedFontUi = localStorage.getItem('clawie-font-ui') || 'inter';
    let selectedFontCode = localStorage.getItem('clawie-font-code') || 'jetbrains';
    let selectedLayoutDensity = localStorage.getItem('clawie-layout-density') || 'comfortable';
    let selectedSidebarLayout = localStorage.getItem('clawie-sidebar-layout') || 'expanded';
    let selectedLeftSidebar = localStorage.getItem('clawie-left-sidebar')
      || (localStorage.getItem('clawie-files-collapsed') === 'true' ? 'hidden' : 'files');
    let selectedCustomSidebarItems = readCustomSidebarItems();
    let selectedCustomAccentToggle = localStorage.getItem('clawie-custom-accent-toggle') === "true";
    let selectedCustomAccentColor = localStorage.getItem('clawie-custom-accent-color') || '#f97316';
    let selectedAmbientGlow = localStorage.getItem('clawie-ambient-glow') !== "false";
    let selectedTerminalGlow = localStorage.getItem('clawie-terminal-glow') === "true";
    let selectedStatusPulsate = localStorage.getItem('clawie-status-pulsate') !== "false";

    let deferredInstallPrompt = null;
    let designPersistenceReady = false;
    let designSaveTimer = null;
    let persistReferenceLayoutMigration = false;

    function webUiDesignSettings() {
      return {
        layout_version: referenceLayoutVersion,
        theme: selectedTheme,
        app_theme: selectedAppTheme,
        font_ui: selectedFontUi,
        font_code: selectedFontCode,
        layout_density: selectedLayoutDensity,
        sidebar_layout: selectedSidebarLayout,
        left_sidebar: selectedLeftSidebar,
        custom_sidebar_items: selectedCustomSidebarItems,
        custom_accent_enabled: selectedCustomAccentToggle,
        custom_accent_color: selectedCustomAccentColor,
        ambient_glow: selectedAmbientGlow,
        terminal_glow: selectedTerminalGlow,
        status_pulsate: selectedStatusPulsate
      };
    }

    async function persistWebUiDesign() {
      if (!designPersistenceReady) return;
      try {
        await fetch('/api/settings', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({ webui_design: webUiDesignSettings() }),
          keepalive: true
        });
      } catch (error) {
        console.warn('Failed to persist WebUI design settings', error);
      }
    }

    function queueWebUiDesignPersist() {
      if (!designPersistenceReady) return;
      clearTimeout(designSaveTimer);
      designSaveTimer = setTimeout(persistWebUiDesign, 250);
    }

    async function restoreWebUiDesign() {
      try {
        const response = await fetch('/api/settings');
        const result = await response.json();
        const design = result?.settings?.webui_design;
        if (!response.ok || !result.ok || !design || typeof design !== 'object') return;
        if (design.theme) applyTheme(design.theme);
        if (design.app_theme) applyAppTheme(design.app_theme);
        if (design.font_ui) applyFontUi(design.font_ui);
        if (design.font_code) applyFontCode(design.font_code);
        if (design.layout_density) applyLayoutDensity(design.layout_density);
        if (design.sidebar_layout) applySidebarLayout(design.sidebar_layout);
        const savedLayoutIsCurrent = design.layout_version === referenceLayoutVersion;
        if (savedLayoutIsCurrent && design.left_sidebar && !migratedReferenceLayout) {
          applyLeftSidebar(design.left_sidebar);
        } else if (!savedLayoutIsCurrent) {
          applyLeftSidebar('files');
          persistReferenceLayoutMigration = true;
        }
        if (Array.isArray(design.custom_sidebar_items)) {
          selectedCustomSidebarItems = sanitizeCustomSidebarItems(design.custom_sidebar_items);
          localStorage.setItem('clawie-custom-sidebar-items', JSON.stringify(selectedCustomSidebarItems));
          renderCustomSidebar();
          renderCustomSidebarSettings();
        }
        if (typeof design.ambient_glow === 'boolean') applyAmbientGlow(design.ambient_glow);
        if (typeof design.terminal_glow === 'boolean') applyTerminalGlow(design.terminal_glow);
        if (typeof design.status_pulsate === 'boolean') applyStatusPulsate(design.status_pulsate);
        applyCustomAccent(
          design.custom_accent_enabled === true,
          design.custom_accent_color || selectedCustomAccentColor
        );
      } catch (error) {
        console.warn('Failed to restore saved WebUI design settings', error);
      } finally {
        designPersistenceReady = true;
        if (persistReferenceLayoutMigration) persistWebUiDesign();
      }
    }

    async function refreshTerminalConnection() {
      try {
        const response = await fetch('/api/terminal-connection');
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Terminal status unavailable');
        const ready = result.ready === true;
        const label = `${result.provider} · ${result.model}`;
        terminalConnection.textContent = ready ? `Terminal ready · ${label}` : `Terminal needs API key · ${label}`;
        terminalConnection.className = 'status-pill ' + (ready ? 'saved' : 'error');
        terminalConnection.title = ready
          ? `Provider: ${result.provider}; model: ${result.model}; credentials from ${result.credential_source}`
          : `Provider: ${result.provider}; no API key found in the terminal environment or Clawie settings`;
        terminalConnectionDetail.textContent = ready
          ? `${label} · API key available from ${result.credential_source}${result.base_url_configured ? ' · custom base URL' : ''}`
          : `${label} · no API key is available to the terminal`;
        if (result.model && result.model !== selectedModel && settingsModal.hidden) {
          selectedModel = result.model;
          if (result.provider) selectedProvider = result.provider;
          localStorage.setItem('clawie-model-setting', selectedModel);
          localStorage.setItem('clawie-provider', selectedProvider);
          updateCodeContextStrip();
          updateCodeHome();
          syncInstancePanel();
        }
      } catch (error) {
        terminalConnection.textContent = 'Terminal status unavailable';
        terminalConnection.className = 'status-pill error';
        terminalConnectionDetail.textContent = 'Could not read the terminal connection status.';
      }
    }

    function developerConnectionBody(production = false) {
      return JSON.stringify({
        directory: locationPath.value,
        production
      });
    }

    function developerStatusLine(value, fallback) {
      if (!value || typeof value !== 'string') return fallback;
      return value.split('\n').find(line => line.trim())?.trim() || fallback;
    }

    function setDeveloperActionBusy(button, busy, busyLabel) {
      if (!button) return;
      if (busy) {
        button.dataset.idleLabel = button.textContent;
        button.textContent = busyLabel;
        button.disabled = true;
      } else {
        button.textContent = button.dataset.idleLabel || button.textContent;
        button.disabled = false;
      }
    }

    async function refreshDeveloperConnections() {
      const directory = locationPath.value.trim();
      developerConnectionWorkspace.textContent = directory || 'Choose a workspace';
      if (!directory) {
        githubConnectionDot.className = 'status-dot error';
        vercelConnectionDot.className = 'status-dot error';
        githubConnectionDetail.textContent = 'Choose a workspace before connecting GitHub.';
        vercelConnectionDetail.textContent = 'Choose a workspace before connecting Vercel.';
        githubPushBtn.disabled = true;
        vercelPreviewBtn.disabled = true;
        vercelProductionBtn.disabled = true;
        return;
      }

      developerConnectionsRefreshBtn.disabled = true;
      developerConnectionsRefreshBtn.textContent = 'Checking…';
      githubConnectionDot.className = 'status-dot testing';
      vercelConnectionDot.className = 'status-dot testing';
      try {
        const response = await fetch('/api/developer-connections/status', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: developerConnectionBody()
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Connection status unavailable');

        const github = result.github || {};
        const repository = github.git_repository
          ? `${github.branch || 'detached HEAD'}${github.remote ? ` · ${github.remote}` : ' · no origin'}${github.dirty ? ' · uncommitted changes' : ''}`
          : 'Selected folder is not a Git repository';
        githubConnectionDot.className = 'status-dot ' + (github.connected ? 'success' : 'error');
        githubConnectionDetail.textContent = `${developerStatusLine(github.detail, github.connected ? 'GitHub CLI connected' : 'GitHub CLI not connected')} · ${repository}`;
        githubConnectBtn.disabled = github.installed === false;
        githubPushBtn.disabled = !github.git_repository || !github.remote;

        const vercel = result.vercel || {};
        const project = vercel.linked
          ? `Linked project ${vercel.project_id || ''}`.trim()
          : 'Workspace is not linked yet; first deploy will link it';
        vercelConnectionDot.className = 'status-dot ' + (vercel.connected ? 'success' : 'error');
        vercelConnectionDetail.textContent = `${developerStatusLine(vercel.detail, vercel.connected ? 'Vercel CLI connected' : 'Vercel CLI not connected')} · ${project}`;
        vercelConnectBtn.disabled = vercel.installed === false;
        vercelPreviewBtn.disabled = !vercel.connected;
        vercelProductionBtn.disabled = !vercel.connected;
      } catch (error) {
        githubConnectionDot.className = 'status-dot error';
        vercelConnectionDot.className = 'status-dot error';
        githubConnectionDetail.textContent = error.message || 'Could not read GitHub status.';
        vercelConnectionDetail.textContent = error.message || 'Could not read Vercel status.';
        developerConnectionLog.textContent = error.message || 'Connection status failed.';
      } finally {
        developerConnectionsRefreshBtn.disabled = false;
        developerConnectionsRefreshBtn.textContent = 'Refresh status';
      }
    }

    async function runDeveloperAction(endpoint, button, busyLabel, production = false) {
      setDeveloperActionBusy(button, true, busyLabel);
      developerConnectionLog.textContent = `${busyLabel} in ${locationPath.value}…`;
      try {
        const response = await fetch(endpoint, {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: developerConnectionBody(production)
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Action failed');
        developerConnectionLog.textContent = result.output || result.message || 'Action completed.';
      } catch (error) {
        developerConnectionLog.textContent = `Error: ${error.message || 'Action failed'}`;
      } finally {
        setDeveloperActionBusy(button, false, busyLabel);
        refreshDeveloperConnections();
      }
    }

    // Appearance helpers
    function applyFontUi(font) {
      document.documentElement.dataset.fontUi = font;
      localStorage.setItem('clawie-font-ui', font);
      selectedFontUi = font;
      if (settingsFontUi) settingsFontUi.value = font;
      queueWebUiDesignPersist();
    }

    function applyFontCode(font) {
      document.documentElement.dataset.fontCode = font;
      localStorage.setItem('clawie-font-code', font);
      selectedFontCode = font;
      if (settingsFontCode) settingsFontCode.value = font;
      queueWebUiDesignPersist();
    }

    function applyLayoutDensity(density) {
      document.documentElement.dataset.layoutDensity = density;
      localStorage.setItem('clawie-layout-density', density);
      selectedLayoutDensity = density;
      if (settingsLayoutDensity) settingsLayoutDensity.value = density;
      queueWebUiDesignPersist();
    }

    function applySidebarLayout(layout) {
      document.documentElement.dataset.sidebarLayout = layout;
      localStorage.setItem('clawie-sidebar-layout', layout);
      selectedSidebarLayout = layout;
      if (settingsSidebarLayout) settingsSidebarLayout.value = layout;
      queueWebUiDesignPersist();
    }

    function sanitizeCustomSidebarItems(items) {
      return items
        .filter(item => item && typeof item.title === 'string' && typeof item.body === 'string')
        .slice(0, 20)
        .map(item => ({ title: item.title.trim().slice(0, 80), body: item.body.trim().slice(0, 1000) }))
        .filter(item => item.title || item.body);
    }

    function readCustomSidebarItems() {
      try {
        return sanitizeCustomSidebarItems(JSON.parse(localStorage.getItem('clawie-custom-sidebar-items') || '[]'));
      } catch (_) {
        return [];
      }
    }

    function saveCustomSidebarItems() {
      localStorage.setItem('clawie-custom-sidebar-items', JSON.stringify(selectedCustomSidebarItems));
      renderCustomSidebar();
      renderCustomSidebarSettings();
      queueWebUiDesignPersist();
    }

    function renderCustomSidebar() {
      const fileContent = document.querySelector('#file-sidebar-content');
      const customContent = document.querySelector('#custom-sidebar-content');
      if (!fileContent || !customContent) return;
      const useCustomPanels = selectedLeftSidebar === 'custom';
      fileContent.hidden = useCustomPanels;
      customContent.hidden = !useCustomPanels;
      customContent.replaceChildren();
      if (!useCustomPanels) return;
      const heading = document.createElement('h2');
      heading.textContent = 'Panels';
      customContent.append(heading);
      if (selectedCustomSidebarItems.length === 0) {
        const empty = document.createElement('p');
        empty.className = 'custom-sidebar-empty';
        empty.textContent = 'No custom panels yet. Add one in Settings → Appearance.';
        customContent.append(empty);
        return;
      }
      selectedCustomSidebarItems.forEach(item => {
        const card = document.createElement('section');
        card.className = 'custom-sidebar-card';
        const title = document.createElement('h3');
        title.textContent = item.title || 'Untitled panel';
        const body = document.createElement('p');
        body.textContent = item.body;
        card.append(title, body);
        customContent.append(card);
      });
    }

    function renderCustomSidebarSettings() {
      if (!customSidebarItems) return;
      customSidebarItems.replaceChildren();
      selectedCustomSidebarItems.forEach((item, index) => {
        const row = document.createElement('div');
        row.style.cssText = 'display:flex; align-items:center; justify-content:space-between; gap:0.75rem; border:1px solid var(--border); border-radius:var(--radius-sm); padding:0.45rem 0.6rem;';
        const text = document.createElement('span');
        text.style.cssText = 'font-size:0.75rem; color:var(--text-secondary); overflow:hidden; text-overflow:ellipsis; white-space:nowrap;';
        text.textContent = item.title || item.body;
        const remove = document.createElement('button');
        remove.type = 'button';
        remove.className = 'settings-btn-secondary';
        remove.textContent = 'Remove';
        remove.style.cssText = 'padding:0.25rem 0.5rem; font-size:0.68rem;';
        remove.addEventListener('click', () => {
          selectedCustomSidebarItems.splice(index, 1);
          saveCustomSidebarItems();
        });
        row.append(text, remove);
        customSidebarItems.append(row);
      });
    }

    function applyLeftSidebar(content) {
      const next = ['files', 'custom', 'hidden'].includes(content) ? content : 'files';
      selectedLeftSidebar = next;
      localStorage.setItem('clawie-left-sidebar', next);
      localStorage.setItem('clawie-files-collapsed', next === 'hidden');
      const leftSidebar = document.querySelector('.sidebar');
      if (leftSidebar) leftSidebar.classList.toggle('collapsed', next === 'hidden');
      if (settingsLeftSidebarContent) settingsLeftSidebarContent.value = next;
      if (customSidebarSettings) customSidebarSettings.hidden = next !== 'custom';
      renderCustomSidebar();
      renderCustomSidebarSettings();
      queueWebUiDesignPersist();
    }

    function applyAmbientGlow(enabled) {
      document.documentElement.dataset.ambientGlow = enabled ? "true" : "false";
      localStorage.setItem('clawie-ambient-glow', enabled ? "true" : "false");
      selectedAmbientGlow = enabled;
      if (settingsAmbientGlow) settingsAmbientGlow.checked = enabled;
      queueWebUiDesignPersist();
    }

    function applyTerminalGlow(enabled) {
      document.documentElement.dataset.terminalGlow = enabled ? "true" : "false";
      localStorage.setItem('clawie-terminal-glow', enabled ? "true" : "false");
      selectedTerminalGlow = enabled;
      if (settingsTerminalGlow) settingsTerminalGlow.checked = enabled;
      queueWebUiDesignPersist();
    }

    function applyStatusPulsate(enabled) {
      document.documentElement.dataset.statusPulsate = enabled ? "true" : "false";
      localStorage.setItem('clawie-status-pulsate', enabled ? "true" : "false");
      selectedStatusPulsate = enabled;
      if (settingsStatusPulsate) settingsStatusPulsate.checked = enabled;
      queueWebUiDesignPersist();
    }

    function applyCustomAccent(enabled, hexColor) {
      selectedCustomAccentToggle = enabled;
      selectedCustomAccentColor = hexColor;
      localStorage.setItem('clawie-custom-accent-toggle', enabled ? "true" : "false");
      localStorage.setItem('clawie-custom-accent-color', hexColor);

      if (settingsCustomAccentToggle) settingsCustomAccentToggle.checked = enabled;
      if (settingsCustomAccentColor) settingsCustomAccentColor.value = hexColor;

      if (enabled && hexColor) {
        const r = parseInt(hexColor.slice(1, 3), 16);
        const g = parseInt(hexColor.slice(3, 5), 16);
        const b = parseInt(hexColor.slice(5, 7), 16);
        
        document.documentElement.style.setProperty('--accent-rgb', `${r}, ${g}, ${b}`);
        document.documentElement.style.setProperty('--accent-hover', adjustColorBrightness(hexColor, -15));
        
        document.querySelectorAll('.theme-opt').forEach(opt => opt.classList.remove('active'));
      } else {
        applyTheme(selectedTheme);
      }
      queueWebUiDesignPersist();
    }

    function adjustColorBrightness(hex, percent) {
      let r = parseInt(hex.slice(1, 3), 16);
      let g = parseInt(hex.slice(3, 5), 16);
      let b = parseInt(hex.slice(5, 7), 16);

      r = Math.min(255, Math.max(0, r + (r * percent / 100)));
      g = Math.min(255, Math.max(0, g + (g * percent / 100)));
      b = Math.min(255, Math.max(0, b + (b * percent / 100)));

      const rHex = Math.round(r).toString(16).padStart(2, '0');
      const gHex = Math.round(g).toString(16).padStart(2, '0');
      const bHex = Math.round(b).toString(16).padStart(2, '0');
      
      return `#${rHex}${gHex}${bHex}`;
    }

    // INITIAL APPLICATION OF THEMES & APPEARANCE
    applyAppTheme(selectedAppTheme);
    applyTheme(selectedTheme);
    applyFontUi(selectedFontUi);
    applyFontCode(selectedFontCode);
    applyLayoutDensity(selectedLayoutDensity);
    applySidebarLayout(selectedSidebarLayout);
    applyLeftSidebar(selectedLeftSidebar);
    applyAmbientGlow(selectedAmbientGlow);
    applyTerminalGlow(selectedTerminalGlow);
    applyStatusPulsate(selectedStatusPulsate);
    applyCustomAccent(selectedCustomAccentToggle, selectedCustomAccentColor);
    restoreWebUiDesign();
    refreshTerminalConnection();

    function providerCatalogKeyInput(provider) {
      if (provider === 'openrouter') return settingsOpenRouterKey;
      if (provider === 'nous') return settingsNousKey;
      return null;
    }

    function providerDisplayName(provider) {
      if (provider === 'openrouter') return 'OpenRouter';
      if (provider === 'nous') return 'Nous Research';
      return provider;
    }

    function renderProviderModels(query = '') {
      if (!discoveredProviderModels.length) return;
      const normalized = query.trim().toLowerCase();
      const current = settingsModel.value || selectedModel;
      const visible = discoveredProviderModels.filter(model => {
        if (!normalized) return true;
        return `${model.name || ''} ${model.id}`.toLowerCase().includes(normalized);
      });
      settingsModel.replaceChildren();
      visible.forEach(model => {
        const option = document.createElement('option');
        option.value = model.id;
        const context = model.context_length ? ` · ${Number(model.context_length).toLocaleString()} ctx` : '';
        option.textContent = `${model.name || model.id}${context}`;
        option.title = model.id;
        settingsModel.append(option);
      });
      if (visible.some(model => model.id === current)) {
        settingsModel.value = current;
      } else if (visible.some(model => model.id === selectedModel)) {
        settingsModel.value = selectedModel;
      }
      settingsModel.disabled = visible.length === 0;
      if (!visible.length) {
        const empty = document.createElement('option');
        empty.textContent = 'No matching models';
        empty.value = '';
        settingsModel.append(empty);
      }
    }

    function updateProviderCatalogUi() {
      const provider = settingsProvider.value;
      const supportsCatalog = provider === 'openrouter' || provider === 'nous';
      document.querySelectorAll('.provider-key-row').forEach(row => {
        row.style.display = row.dataset.providerKey === provider ? 'flex' : 'none';
      });
      settingsLoadModelsBtn.disabled = !supportsCatalog;
      settingsModelSearch.disabled = !supportsCatalog;
      settingsModelSearch.placeholder = supportsCatalog
        ? `Filter ${providerDisplayName(provider)} models`
        : 'Live model discovery is available for OpenRouter and Nous Research';
      if (supportsCatalog) {
        discoveredProviderModels = providerModelCatalogs[provider] || [];
        if (discoveredProviderModels.length) {
          renderProviderModels(settingsModelSearch.value);
          settingsModelStatus.textContent = `${discoveredProviderModels.length.toLocaleString()} models loaded from ${providerDisplayName(provider)}.`;
          settingsModelStatus.className = 'provider-model-status success';
        } else {
          settingsModel.replaceChildren();
          const current = document.createElement('option');
          current.value = selectedModel;
          current.textContent = selectedModel;
          settingsModel.append(current);
          settingsModel.disabled = false;
          settingsModelStatus.textContent = `Add or use the saved ${providerDisplayName(provider)} key, then load its models.`;
          settingsModelStatus.className = 'provider-model-status';
        }
      } else {
        settingsModel.replaceChildren();
        builtinModelOptions.forEach(model => {
          const option = document.createElement('option');
          option.value = model.value;
          option.textContent = model.label;
          settingsModel.append(option);
        });
        settingsModel.disabled = false;
        if (builtinModelOptions.some(model => model.value === selectedModel)) {
          settingsModel.value = selectedModel;
        }
        settingsModelStatus.textContent = 'The built-in Clawie model list is available for this provider.';
        settingsModelStatus.className = 'provider-model-status';
      }
    }

    async function loadProviderModels() {
      const provider = settingsProvider.value;
      if (provider !== 'openrouter' && provider !== 'nous') {
        settingsModelStatus.textContent = 'Choose OpenRouter or Nous Research to load a live model catalog.';
        settingsModelStatus.className = 'provider-model-status error';
        return;
      }
      const keyInput = providerCatalogKeyInput(provider);
      const hasSavedKey = configuredProviderKeys[provider];
      if (!keyInput.value.trim() && !hasSavedKey) {
        const article = provider === 'openrouter' ? 'an' : 'a';
        settingsModelStatus.textContent = `Add ${article} ${providerDisplayName(provider)} API key first.`;
        settingsModelStatus.className = 'provider-model-status error';
        keyInput.focus();
        return;
      }
      settingsLoadModelsBtn.disabled = true;
      settingsLoadModelsBtn.textContent = 'Loading…';
      settingsModelStatus.textContent = `Checking ${providerDisplayName(provider)}…`;
      settingsModelStatus.className = 'provider-model-status';
      try {
        const response = await fetch('/api/provider-models', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({ provider, api_key: keyInput.value.trim() || null })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Could not load models');
        discoveredProviderModels = Array.isArray(result.models) ? result.models : [];
        providerModelCatalogs[provider] = discoveredProviderModels;
        settingsModelSearch.value = '';
        renderProviderModels();
        settingsModelStatus.textContent = `${discoveredProviderModels.length.toLocaleString()} models loaded. Choose one below.`;
        settingsModelStatus.className = 'provider-model-status success';
      } catch (error) {
        settingsModelStatus.textContent = error.message || 'Could not load models.';
        settingsModelStatus.className = 'provider-model-status error';
      } finally {
        settingsLoadModelsBtn.disabled = false;
        settingsLoadModelsBtn.textContent = 'Load models';
      }
    }

    async function openSettingsPanel(focusTarget = 'openai') {
      try {
        const response = await fetch('/api/settings');
        const res = await response.json();
        if (response.ok && res.ok && res.settings) {
          const s = res.settings;
          if (s.provider) selectedProvider = s.provider;
          if (s.model) selectedModel = s.model;
          if (s.OPENAI_API_KEY) localStorage.setItem('clawie-openai-key', s.OPENAI_API_KEY);
          if (s.ANTHROPIC_API_KEY) localStorage.setItem('clawie-anthropic-key', s.ANTHROPIC_API_KEY);
          if (s.GEMINI_API_KEY) localStorage.setItem('clawie-gemini-key', s.GEMINI_API_KEY);
          if (s.OPENAI_BASE_URL) localStorage.setItem('clawie-openai-url', s.OPENAI_BASE_URL);
          if (s.GEMINI_BASE_URL) localStorage.setItem('clawie-gemini-url', s.GEMINI_BASE_URL);
          if (s.XAI_API_KEY) localStorage.setItem('clawie-xai-key', s.XAI_API_KEY);
          if (s.XAI_BASE_URL) localStorage.setItem('clawie-xai-url', s.XAI_BASE_URL);
          if (s.MOONSHOT_API_KEY) localStorage.setItem('clawie-kimi-key', s.MOONSHOT_API_KEY);
          if (s.MOONSHOT_BASE_URL) localStorage.setItem('clawie-kimi-url', s.MOONSHOT_BASE_URL);
          if (s.CLAWIE_LEAN_MODE) selectedLeanMode = s.CLAWIE_LEAN_MODE;
          if (s.CLAWIE_MAX_TURNS) selectedMaxTurns = parseInt(s.CLAWIE_MAX_TURNS, 10);
          if (s.CLAWIE_MAX_BUDGET_TOKENS) selectedTokenBudget = parseInt(s.CLAWIE_MAX_BUDGET_TOKENS, 10);
          configuredProviderKeys.openrouter = Boolean(s.OPENROUTER_API_KEY_configured);
          configuredProviderKeys.nous = Boolean(s.NOUS_API_KEY_configured);
        }
      } catch (e) {
        console.warn('Failed to load settings from backend, using local defaults', e);
      }

      settingsProvider.value = selectedProvider;
      settingsAppTheme.value = selectedAppTheme;
      settingsModel.value = selectedModel;
      settingsLeanMode.value = selectedLeanMode;
      settingsMaxTurns.value = selectedMaxTurns;
      maxTurnsVal.textContent = selectedMaxTurns;
      settingsTokenBudget.value = selectedTokenBudget || '';

      settingsOpenAiKey.value = localStorage.getItem('clawie-openai-key') || '';
      settingsAnthropicKey.value = localStorage.getItem('clawie-anthropic-key') || '';
      settingsGeminiKey.value = localStorage.getItem('clawie-gemini-key') || '';
      settingsOpenAiUrl.value = localStorage.getItem('clawie-openai-url') || '';
      settingsGeminiUrl.value = localStorage.getItem('clawie-gemini-url') || '';
      settingsXaiKey.value = localStorage.getItem('clawie-xai-key') || '';
      settingsXaiUrl.value = localStorage.getItem('clawie-xai-url') || '';
      settingsKimiKey.value = localStorage.getItem('clawie-kimi-key') || '';
      settingsKimiUrl.value = localStorage.getItem('clawie-kimi-url') || '';
      settingsOpenRouterKey.value = '';
      settingsNousKey.value = '';
      settingsOpenRouterKeyState.textContent = configuredProviderKeys.openrouter
        ? 'Saved securely in Clawie settings'
        : 'Not saved';
      settingsNousKeyState.textContent = configuredProviderKeys.nous
        ? 'Saved securely in Clawie settings'
        : 'Not saved';
      updateProviderCatalogUi();
      
      applyAppTheme(selectedAppTheme);
      applyTheme(selectedTheme);
      applyFontUi(selectedFontUi);
      applyFontCode(selectedFontCode);
      applyLayoutDensity(selectedLayoutDensity);
      applySidebarLayout(selectedSidebarLayout);
      applyLeftSidebar(selectedLeftSidebar);
      applyAmbientGlow(selectedAmbientGlow);
      applyTerminalGlow(selectedTerminalGlow);
      applyStatusPulsate(selectedStatusPulsate);
      applyCustomAccent(selectedCustomAccentToggle, selectedCustomAccentColor);

      settingsConnStatusContainer.style.display = 'none';
      settingsModal.hidden = false;

      // Select active tab button and content
      document.querySelectorAll('.settings-tab-btn').forEach(b => b.classList.toggle('active', b.dataset.tab === 'tab-appearance'));
      document.querySelectorAll('.settings-tab-content').forEach(c => c.classList.toggle('active', c.id === 'tab-appearance'));

      const target = focusTarget === 'anthropic'
        ? settingsAnthropicKey
        : focusTarget === 'base-url'
          ? settingsOpenAiUrl
          : settingsOpenAiKey;
      requestAnimationFrame(() => {
        target.focus();
        target.scrollIntoView({ block: 'center', behavior: 'smooth' });
      });
    }

    function classifyChatError(message, isFetchFailure) {
      if (isFetchFailure) {
        return {
          severity: 'critical',
          text: 'The local Web UI server is not reachable. Open the newest URL printed by `./clawie webui` and keep that terminal window running.',
          button: 'Use latest Web UI URL'
        };
      }
      if (/anthropic|claude/i.test(message) && /401|unauthorized|api key|auth|credential|token/i.test(message)) {
        return {
          text: 'Anthropic authentication failed. Add a valid Anthropic API key or restart `./clawie webui` from a terminal that has `ANTHROPIC_API_KEY` exported.',
          button: 'Open Anthropic API Settings',
          focus: 'anthropic'
        };
      }
      if (/base url|OPENAI_BASE_URL|invalid url|connection refused|name resolution|dns/i.test(message)) {
        return {
          text: 'The custom OpenAI base URL looks unreachable or invalid. Check the base URL, or clear it to use the default OpenAI endpoint.',
          button: 'Open Base URL Settings',
          focus: 'base-url'
        };
      }
      if (/401|unauthorized|api key|incorrect api key|invalid_request_error|missing openai credentials|dummy|credential/i.test(message)) {
        return {
          text: 'OpenAI authentication failed. Add a valid OpenAI API key here, or restart `./clawie webui` from a terminal that has `OPENAI_API_KEY` exported.',
          button: 'Open OpenAI API Settings',
          focus: 'openai'
        };
      }
      if (/gemini|google/i.test(message) && /401|unauthorized|api key|auth|credential|token|GEMINI_API_KEY|GOOGLE_API_KEY/i.test(message)) {
        return {
          text: 'Gemini authentication failed. Add a valid Gemini API key or restart `./clawie webui` from a terminal that has `GEMINI_API_KEY` exported.',
          button: 'Open Gemini API Settings',
          focus: 'gemini'
        };
      }
      if (/rate limit|429|quota|billing|insufficient_quota/i.test(message)) {
        return {
          text: 'The provider rejected the request because of rate limits, quota, or billing. Check your provider dashboard, then retry.',
          button: 'Open API Settings',
          focus: 'openai'
        };
      }
      return null;
    }

    function createErrorActionPanel(action) {
      const panel = document.createElement('div');
      panel.className = 'error-action-panel' + (action.severity === 'critical' ? ' error-action-critical' : '');
      const text = document.createElement('div');
      text.className = 'error-action-text';
      text.textContent = action.text;
      panel.appendChild(text);
      if (action.focus) {
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'error-action-btn';
        button.textContent = action.button || 'Open Settings';
        button.addEventListener('click', () => openSettingsPanel(action.focus));
        panel.appendChild(button);
      }
      return panel;
    }

    function applyAppTheme(themeName) {
      const supportedThemes = new Set([
        'dark', 'light', 'graphite', 'contrast',
        'tokyo-night', 'dracula', 'nord', 'synthwave'
      ]);
      const nextTheme = supportedThemes.has(themeName) ? themeName : 'dark';
      document.documentElement.dataset.appTheme = nextTheme;
      localStorage.setItem('clawie-app-theme', nextTheme);
      selectedAppTheme = nextTheme;
      if (settingsAppTheme) {
        settingsAppTheme.value = nextTheme;
      }
      const bgColors = {
        light: '#f8fafc',
        graphite: '#111113',
        'tokyo-night': '#1a1b26',
        dracula: '#282a36',
        nord: '#2e3440',
        synthwave: '#2b213a',
        contrast: '#000000',
        dark: '#09090b'
      };
      const themeColor = bgColors[nextTheme] || '#09090b';
      const themeColorMeta = document.querySelector('meta[name="theme-color"]');
      if (themeColorMeta) {
        themeColorMeta.setAttribute('content', themeColor);
      }
      queueWebUiDesignPersist();
    }

    function applyTheme(colorName) {
      const theme = themes[colorName] || themes.orange;
      document.documentElement.style.setProperty('--accent-rgb', theme.rgb);
      document.documentElement.style.setProperty('--accent-hover', theme.hover);
      localStorage.setItem('clawie-theme', colorName);
      selectedTheme = colorName;
      document.querySelectorAll('.theme-opt').forEach(opt => {
        opt.classList.toggle('active', opt.dataset.color === colorName);
      });
      queueWebUiDesignPersist();
    }

    // Tab switching event listener
    document.querySelectorAll('.settings-tabs .settings-tab-btn').forEach(btn => {
      btn.addEventListener('click', () => {
        document.querySelectorAll('.settings-tabs .settings-tab-btn').forEach(b => b.classList.remove('active'));
        document.querySelectorAll('#settings-modal .settings-tab-content').forEach(c => c.classList.remove('active'));
        btn.classList.add('active');
        document.querySelector('#' + btn.dataset.tab).classList.add('active');
        if (btn.dataset.tab === 'tab-connections') refreshDeveloperConnections();
      });
    });

    // Password fields show/hide toggles
    document.querySelectorAll('.password-toggle-btn').forEach(btn => {
      btn.addEventListener('click', () => {
        const input = document.getElementById(btn.dataset.target);
        if (input.type === 'password') {
          input.type = 'text';
          btn.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M17.94 17.94A10.07 10.07 0 0 1 12 20c-7 0-11-8-11-8a18.45 18.45 0 0 1 5.06-5.94M9.9 4.24A9.12 9.12 0 0 1 12 4c7 0 11 8 11 8a18.5 18.5 0 0 1-2.16 3.19m-6.72-1.07a3 3 0 1 1-4.24-4.24"></path><line x1="1" y1="1" x2="23" y2="23"></line></svg>';
        } else {
          input.type = 'password';
          btn.innerHTML = '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M1 12s4-8 11-8 11 8 11 8-4 8-11 8-11-8-11-8z"></path><circle cx="12" cy="12" r="3"></circle></svg>';
        }
      });
    });

    // Update max turns slider span value on slide
    settingsMaxTurns.addEventListener('input', () => {
      maxTurnsVal.textContent = settingsMaxTurns.value;
    });

    settingsProvider.addEventListener('change', () => {
      settingsModelSearch.value = '';
      updateProviderCatalogUi();
    });
    settingsLoadModelsBtn.addEventListener('click', loadProviderModels);
    settingsModelSearch.addEventListener('input', () => {
      renderProviderModels(settingsModelSearch.value);
    });

    developerConnectionsRefreshBtn.addEventListener('click', refreshDeveloperConnections);
    githubConnectBtn.addEventListener('click', () => {
      runDeveloperAction('/api/developer-connections/github/connect', githubConnectBtn, 'Opening Terminal');
    });
    githubPushBtn.addEventListener('click', () => {
      if (!window.confirm('Push the current branch to origin? Uncommitted changes are not included.')) return;
      runDeveloperAction('/api/developer-connections/github/push', githubPushBtn, 'Pushing branch');
    });
    vercelConnectBtn.addEventListener('click', () => {
      runDeveloperAction('/api/developer-connections/vercel/connect', vercelConnectBtn, 'Opening Terminal');
    });
    vercelPreviewBtn.addEventListener('click', () => {
      if (!window.confirm('Create a Vercel preview deployment for this workspace?')) return;
      runDeveloperAction('/api/developer-connections/vercel/deploy', vercelPreviewBtn, 'Deploying preview');
    });
    vercelProductionBtn.addEventListener('click', () => {
      if (!window.confirm('Deploy this workspace to Vercel production? This can update the live site.')) return;
      runDeveloperAction('/api/developer-connections/vercel/deploy', vercelProductionBtn, 'Deploying production', true);
    });

    // Test Connection listener
    settingsTestConnBtn.addEventListener('click', async () => {
      const provider = settingsProvider.value;
      let key;
      let baseUrl;
      if (provider === 'anthropic') {
        key = settingsAnthropicKey.value.trim();
        baseUrl = '';
      } else if (provider === 'gemini') {
        key = settingsGeminiKey.value.trim();
        baseUrl = settingsGeminiUrl.value.trim();
      } else if (provider === 'xai') {
        key = settingsXaiKey.value.trim();
        baseUrl = settingsXaiUrl.value.trim();
      } else if (provider === 'kimi') {
        key = settingsKimiKey.value.trim();
        baseUrl = settingsKimiUrl.value.trim();
      } else if (provider === 'openrouter') {
        key = settingsOpenRouterKey.value.trim();
        baseUrl = 'https://openrouter.ai/api/v1';
      } else if (provider === 'nous') {
        key = settingsNousKey.value.trim();
        baseUrl = 'https://inference-api.nousresearch.com/v1';
      } else {
        key = settingsOpenAiKey.value.trim();
        baseUrl = settingsOpenAiUrl.value.trim();
      }
      const model = settingsModel.value;

      if (!key && !configuredProviderKeys[provider]) {
        settingsConnStatusContainer.style.display = 'flex';
        const dot = settingsConnStatusContainer.querySelector('.status-dot');
        dot.className = 'status-dot error';
        settingsConnStatusText.textContent = 'API Key is empty';
        return;
      }

      settingsConnStatusContainer.style.display = 'flex';
      const dot = settingsConnStatusContainer.querySelector('.status-dot');
      dot.className = 'status-dot testing';
      settingsConnStatusText.textContent = 'Testing connection...';

      try {
        const response = await fetch('/test-connection', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            provider: provider,
            api_key: key,
            base_url: baseUrl || null,
            model: model || null
          })
        });
        const result = await response.json();
        if (response.ok && result.ok) {
          dot.className = 'status-dot success';
          settingsConnStatusText.textContent = 'Connected successfully';
        } else {
          dot.className = 'status-dot error';
          settingsConnStatusText.textContent = result.error || 'Connection failed';
        }
      } catch (e) {
        dot.className = 'status-dot error';
        settingsConnStatusText.textContent = e.message || 'Connection failed';
      }
    });

    terminalConnectionTestBtn.addEventListener('click', async () => {
      terminalConnectionTestBtn.disabled = true;
      terminalConnectionTestBtn.textContent = 'Testing terminal…';
      terminalConnectionDetail.textContent = 'Testing the provider using the credentials available to Clawie in the terminal…';
      try {
        const response = await fetch('/api/terminal-connection/test', { method: 'POST' });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Terminal connection failed');
        terminalConnectionDetail.textContent = 'Terminal connection verified successfully.';
        terminalConnection.className = 'status-pill saved';
      } catch (error) {
        terminalConnectionDetail.textContent = error.message || 'Terminal connection failed.';
        terminalConnection.className = 'status-pill error';
      } finally {
        terminalConnectionTestBtn.disabled = false;
        terminalConnectionTestBtn.textContent = 'Test Terminal Connection';
        refreshTerminalConnection();
      }
    });

    // Custom Accent Color listeners
    settingsCustomAccentToggle.addEventListener('change', () => {
      applyCustomAccent(settingsCustomAccentToggle.checked, settingsCustomAccentColor.value);
    });

    settingsCustomAccentColor.addEventListener('input', () => {
      applyCustomAccent(settingsCustomAccentToggle.checked, settingsCustomAccentColor.value);
    });

    settingsLeftSidebarContent.addEventListener('change', () => {
      applyLeftSidebar(settingsLeftSidebarContent.value);
    });

    customSidebarAdd.addEventListener('click', () => {
      const title = customSidebarTitle.value.trim();
      const body = customSidebarBody.value.trim();
      if (!title && !body) return;
      selectedCustomSidebarItems.push({ title, body });
      selectedCustomSidebarItems = sanitizeCustomSidebarItems(selectedCustomSidebarItems);
      customSidebarTitle.value = '';
      customSidebarBody.value = '';
      applyLeftSidebar('custom');
      saveCustomSidebarItems();
    });

    settingsToggle.addEventListener('click', () => openSettingsPanel());

    settingsClose.addEventListener('click', () => {
      settingsModal.hidden = true;
    });

    window.addEventListener('click', event => {
      if (event.target === settingsModal) {
        settingsModal.hidden = true;
      }
    });

    document.querySelectorAll('.theme-opt').forEach(opt => {
      opt.addEventListener('click', () => {
        applyTheme(opt.dataset.color);
        applyCustomAccent(false, selectedCustomAccentColor);
      });
    });

    settingsAppTheme.addEventListener('change', () => {
      applyAppTheme(settingsAppTheme.value);
    });

    settingsSaveBtn.addEventListener('click', async () => {
      applyAppTheme(settingsAppTheme.value);
      selectedModel = settingsModel.value;
      selectedProvider = settingsProvider.value;
      selectedLeanMode = settingsLeanMode.value;
      selectedMaxTurns = parseInt(settingsMaxTurns.value, 10) || 64;
      selectedTokenBudget = parseInt(settingsTokenBudget.value, 10) || 12000;
      if (typeof updateCodeContextStrip === 'function') updateCodeContextStrip();

      localStorage.setItem('clawie-model-setting', selectedModel);
      localStorage.setItem('clawie-provider', selectedProvider);
      localStorage.setItem('clawie-openai-key', settingsOpenAiKey.value.trim());
      localStorage.setItem('clawie-anthropic-key', settingsAnthropicKey.value.trim());
      localStorage.setItem('clawie-gemini-key', settingsGeminiKey.value.trim());
      localStorage.setItem('clawie-openai-url', settingsOpenAiUrl.value.trim());
      localStorage.setItem('clawie-gemini-url', settingsGeminiUrl.value.trim());
      localStorage.setItem('clawie-xai-key', settingsXaiKey.value.trim());
      localStorage.setItem('clawie-xai-url', settingsXaiUrl.value.trim());
      localStorage.setItem('clawie-kimi-key', settingsKimiKey.value.trim());
      localStorage.setItem('clawie-kimi-url', settingsKimiUrl.value.trim());
      localStorage.setItem('clawie-lean-mode', selectedLeanMode);
      localStorage.setItem('clawie-max-turns', selectedMaxTurns.toString());
      localStorage.setItem('clawie-token-budget', selectedTokenBudget.toString());

      // Save appearance fields
      applyFontUi(settingsFontUi.value);
      applyFontCode(settingsFontCode.value);
      applyLayoutDensity(settingsLayoutDensity.value);
      applySidebarLayout(settingsSidebarLayout.value);
      applyLeftSidebar(settingsLeftSidebarContent.value);
      applyAmbientGlow(settingsAmbientGlow.checked);
      applyTerminalGlow(settingsTerminalGlow.checked);
      applyStatusPulsate(settingsStatusPulsate.checked);
      applyCustomAccent(settingsCustomAccentToggle.checked, settingsCustomAccentColor.value);

      try {
        const payload = {
          provider: selectedProvider,
          model: selectedModel,
          OPENAI_API_KEY: settingsOpenAiKey.value.trim() || null,
          ANTHROPIC_API_KEY: settingsAnthropicKey.value.trim() || null,
          GEMINI_API_KEY: settingsGeminiKey.value.trim() || null,
          XAI_API_KEY: settingsXaiKey.value.trim() || null,
          MOONSHOT_API_KEY: settingsKimiKey.value.trim() || null,
          OPENAI_BASE_URL: settingsOpenAiUrl.value.trim() || null,
          GEMINI_BASE_URL: settingsGeminiUrl.value.trim() || null,
          XAI_BASE_URL: settingsXaiUrl.value.trim() || null,
          MOONSHOT_BASE_URL: settingsKimiUrl.value.trim() || null,
          CLAWIE_LEAN_MODE: selectedLeanMode,
          CLAWIE_MAX_TURNS: selectedMaxTurns,
          CLAWIE_MAX_BUDGET_TOKENS: selectedTokenBudget,
          webui_design: webUiDesignSettings()
        };
        const openRouterKey = settingsOpenRouterKey.value.trim();
        const nousKey = settingsNousKey.value.trim();
        if (openRouterKey) payload.OPENROUTER_API_KEY = openRouterKey;
        if (nousKey) payload.NOUS_API_KEY = nousKey;
        payload.OPENROUTER_BASE_URL = 'https://openrouter.ai/api/v1';
        payload.NOUS_BASE_URL = 'https://inference-api.nousresearch.com/v1';
        const response = await fetch('/api/settings', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify(payload)
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Could not save settings');
        if (openRouterKey) configuredProviderKeys.openrouter = true;
        if (nousKey) configuredProviderKeys.nous = true;
      } catch (e) {
        console.error('Failed to persist settings to backend disk', e);
        setStatus(e.message || 'Could not save settings', 'error');
        return;
      }

      settingsModal.hidden = true;
      syncInstancePanel();
      setStatus('Settings applied successfully', 'saved');
    });

    window.addEventListener('beforeinstallprompt', event => {
      event.preventDefault();
      deferredInstallPrompt = event;
      settingsInstallStatus.textContent = 'Clawie is ready to install as a browser app. We will launch an IDE soon.';
    });

    window.addEventListener('appinstalled', () => {
      deferredInstallPrompt = null;
      settingsInstallStatus.textContent = 'Clawie was installed successfully.';
      setStatus('Clawie app installed', 'saved');
    });

    settingsInstallApp.addEventListener('click', async () => {
      if (window.matchMedia('(display-mode: standalone)').matches || window.navigator.standalone) {
        settingsInstallStatus.textContent = 'Clawie is already running as an installed app.';
        return;
      }
      if (deferredInstallPrompt) {
        deferredInstallPrompt.prompt();
        const choice = await deferredInstallPrompt.userChoice;
        deferredInstallPrompt = null;
        settingsInstallStatus.textContent = choice.outcome === 'accepted'
          ? 'Install accepted. Clawie will appear in your app launcher. We will launch an IDE soon.'
          : 'Install dismissed. You can try again from your browser install menu. We will launch an IDE soon.';
        return;
      }
      settingsInstallStatus.textContent = 'Use your browser menu to install this page as an app. In Safari, choose File > Add to Dock. We will launch an IDE soon.';
    });

    const newFileModal = document.querySelector('#new-file-modal');
    const newFileClose = document.querySelector('#new-file-close');
    const newFilenameInput = document.querySelector('#new-filename-input');
    const newFileCreateBtn = document.querySelector('#new-file-create-btn');

    document.querySelector('#new-file').addEventListener('click', () => {
      newFilenameInput.value = '';
      newFileModal.hidden = false;
      newFilenameInput.focus();
    });

    newFileClose.addEventListener('click', () => {
      newFileModal.hidden = true;
    });

    window.addEventListener('click', event => {
      if (event.target === newFileModal) {
        newFileModal.hidden = true;
      }
    });

    newFilenameInput.addEventListener('keydown', e => {
      if (e.key === 'Enter') {
        newFileCreateBtn.click();
      }
    });

    newFileCreateBtn.addEventListener('click', async () => {
      const filename = newFilenameInput.value.trim();
      if (!filename) return;
      newFileModal.hidden = true;
      try {
        setStatus('Creating ' + filename + '...', 'busy');
        const response = await fetch('/save', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            directory: locationPath.value,
            filename: filename,
            code: '',
            improvements: 'Created empty file'
          })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Create failed');
        await refreshFiles();
        
        const fileButtons = document.querySelectorAll('.file');
        for (const btn of fileButtons) {
          const span = btn.querySelector('span');
          const name = span ? span.textContent : btn.textContent;
          if (name === filename) {
            btn.click();
            break;
          }
        }
        setStatus('Created ' + filename, 'saved');
      } catch (error) {
        setStatus(error.message, 'error');
      }
    });

    if ('serviceWorker' in navigator) {
      navigator.serviceWorker.getRegistrations()
        .then(registrations => Promise.all(registrations.map(registration => registration.unregister())))
        .catch(() => {});
    }
    if ('caches' in window) {
      caches.keys()
        .then(keys => Promise.all(keys.filter(key => key.startsWith('clawie-webui-')).map(key => caches.delete(key))))
        .catch(() => {});
    }

    applyAppTheme(selectedAppTheme);
    applyTheme(selectedTheme);
    updateUsageDisplay(0, 0);
    if (typeof updateCodeContextStrip === 'function') updateCodeContextStrip();

    // Code page: resizable chat/editor split
    (function initCodeSplit() {
      const handle = document.getElementById('code-split-handle');
      const wrap = document.getElementById('code-workspace-split');
      if (!handle || !wrap) return;
      const saved = localStorage.getItem('clawie-code-chat-width');
      if (saved) wrap.style.setProperty('--code-chat-width', saved);
      let dragging = false;
      handle.addEventListener('pointerdown', (e) => {
        dragging = true;
        handle.classList.add('dragging');
        handle.setPointerCapture(e.pointerId);
      });
      handle.addEventListener('pointermove', (e) => {
        if (!dragging) return;
        const rect = wrap.getBoundingClientRect();
        if (rect.width < 100) return;
        let pct = ((e.clientX - rect.left) / rect.width) * 100;
        pct = Math.max(28, Math.min(68, pct));
        const value = pct.toFixed(1) + '%';
        wrap.style.setProperty('--code-chat-width', value);
        localStorage.setItem('clawie-code-chat-width', value);
      });
      const stop = () => {
        dragging = false;
        handle.classList.remove('dragging');
      };
      handle.addEventListener('pointerup', stop);
      handle.addEventListener('pointercancel', stop);
    })();

    document.getElementById('empty-new-file')?.addEventListener('click', () => {
      document.getElementById('new-file')?.click();
    });
    document.getElementById('empty-ask-clawie')?.addEventListener('click', () => {
      const input = document.getElementById('chat-input');
      if (input) {
        input.focus();
        input.value = 'Create a new file for this project: ';
        input.dispatchEvent(new Event('input'));
      }
    });
    renderInstanceRooms([]);
    setInstanceZoom(instanceZoom);
    const savedWorkspaceView = localStorage.getItem('clawie-workspace-view');
    setWorkspaceView(['code', 'instance', 'automations'].includes(savedWorkspaceView) ? savedWorkspaceView : 'instance');
    initializeAgentDragging();
    setInterval(tickElapsedTimers, 1000);
    setInterval(() => {
      if (!instancePage.hidden) refreshInstances();
    }, 7000);
    setInterval(refreshTerminalConnection, 2000);

    async function initializeLocations() {
      try {
        const response = await fetch('/locations');
        const result = await response.json();
        result.locations.forEach(loc => {
          const opt = document.createElement('option');
          opt.value = loc.path;
          opt.textContent = loc.label;
          locationPreset.append(opt);
        });
        locationPath.value = localStorage.getItem('clawie-location') || result.locations[0].path;
        await refreshFiles();
      } catch (error) { setStatus(error.message, 'error'); }
    }
    initializeLocations();

    const dropOverlay = document.querySelector('#drop-overlay');
    window.addEventListener('dragenter', e => {
      e.preventDefault();
      dropOverlay.style.display = 'flex';
    });
    window.addEventListener('dragover', e => {
      e.preventDefault();
      dropOverlay.style.display = 'flex';
    });
    window.addEventListener('dragleave', e => {
      e.preventDefault();
      if (e.relatedTarget === null || e.clientX <= 0 || e.clientY <= 0 || e.clientX >= window.innerWidth || e.clientY >= window.innerHeight) {
        dropOverlay.style.display = 'none';
      }
    });
    window.addEventListener('drop', async e => {
      e.preventDefault();
      dropOverlay.style.display = 'none';
      
      const files = await collectDroppedFiles(e.dataTransfer);
      if (!files || files.length === 0) {
        setStatus('No readable files found in the dropped item', 'error');
        return;
      }
      
      setStatus(`Uploading ${files.length} file(s)...`, 'uploading');
      
      let uploadedCount = 0;
      for (const item of files) {
        try {
          const file = item.file;
          const content = await readFileAsText(file);
          const response = await fetch('/upload', {
            method: 'POST',
            headers: {'Content-Type': 'application/json'},
            body: JSON.stringify({
              directory: locationPath.value,
              filename: item.path,
              content: content
            })
          });
          const result = await response.json();
          if (!response.ok || !result.ok) throw new Error(result.error || 'Upload failed');
          uploadedCount += 1;
        } catch (error) {
          appendChatMessage('clawie', `Failed to upload **${item.path}**: ${error.message}`);
        }
      }
      
      await refreshFiles();
      appendChatMessage('clawie', `Added **${uploadedCount}** file(s) to workspace.`);
      setStatus(`Uploaded ${uploadedCount} file(s)`, uploadedCount === files.length ? 'saved' : 'unsaved');
    });

    async function collectDroppedFiles(dataTransfer) {
      const items = Array.from(dataTransfer.items || []);
      if (items.length > 0 && items.some(item => typeof item.webkitGetAsEntry === 'function')) {
        const entries = items
          .filter(item => item.kind === 'file')
          .map(item => item.webkitGetAsEntry())
          .filter(Boolean);
        const nested = [];
        for (const entry of entries) {
          nested.push(...await readEntryFiles(entry, ''));
        }
        return nested;
      }
      return Array.from(dataTransfer.files || []).map(file => ({
        file,
        path: file.webkitRelativePath || file.name
      }));
    }

    async function readEntryFiles(entry, parentPath) {
      const entryPath = parentPath ? `${parentPath}/${entry.name}` : entry.name;
      if (entry.isFile) {
        const file = await entryFile(entry);
        return [{ file, path: entryPath }];
      }
      if (!entry.isDirectory) {
        return [];
      }
      const reader = entry.createReader();
      const children = [];
      let batch = [];
      do {
        batch = await readDirectoryBatch(reader);
        children.push(...batch);
      } while (batch.length > 0);

      const files = [];
      for (const child of children) {
        files.push(...await readEntryFiles(child, entryPath));
      }
      return files;
    }

    function entryFile(entry) {
      return new Promise((resolve, reject) => entry.file(resolve, reject));
    }

    function readDirectoryBatch(reader) {
      return new Promise((resolve, reject) => reader.readEntries(resolve, reject));
    }

    function readFileAsText(file) {
      return new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(reader.result);
        reader.onerror = () => reject(reader.error);
        reader.readAsText(file);
      });
    }

    // Speech Recognition Setup
    const voiceInputBtn = document.querySelector('#voice-input-btn');
    const SpeechRecognition = window.SpeechRecognition || window.webkitSpeechRecognition;

    if (!SpeechRecognition) {
      voiceInputBtn.style.display = 'none';
    } else {
      const recognition = new SpeechRecognition();
      recognition.continuous = true;
      recognition.interimResults = true;
      recognition.lang = 'en-US';
      
      let isListening = false;
      let initialText = '';

      function startListening() {
        try {
          initialText = chatInput.value.trim();
          recognition.start();
          isListening = true;
          voiceInputBtn.classList.add('listening-active');
          voiceInputBtn.title = 'Stop voice input';
          setStatus('Listening for speech...', 'listening');
        } catch (e) {
          setStatus('Failed to start speech recognition: ' + e.message, 'error');
        }
      }

      function stopListening() {
        if (!isListening) return;
        try {
          recognition.stop();
        } catch (_) {}
        isListening = false;
        voiceInputBtn.classList.remove('listening-active');
        voiceInputBtn.title = 'Start voice input';
        setStatus('Stopped listening', 'saved');
      }

      voiceInputBtn.addEventListener('click', () => {
        if (isListening) {
          stopListening();
        } else {
          startListening();
        }
      });

      recognition.onresult = event => {
        let finalTranscript = '';
        let interimTranscript = '';
        for (let i = 0; i < event.results.length; ++i) {
          if (event.results[i].isFinal) {
            finalTranscript += event.results[i][0].transcript + ' ';
          } else {
            interimTranscript += event.results[i][0].transcript;
          }
        }
        const fullTranscript = (finalTranscript + interimTranscript).trim();
        chatInput.value = (initialText ? initialText + ' ' : '') + fullTranscript;
        
        chatInput.focus();
        chatInput.style.height = 'auto';
        chatInput.style.height = Math.min(chatInput.scrollHeight, 150) + 'px';
      };

      recognition.onerror = event => {
        if (event.error === 'no-speech' || event.error === 'aborted') {
          return;
        }
        setStatus('Speech error: ' + event.error, 'error');
        stopListening();
      };

      recognition.onend = () => {
        stopListening();
      };
    }

    // Panels Collapsible Setup
    const toggleFilesBtn = document.querySelector('#toggle-files-btn');
    const toggleFoldersBtn = document.querySelector('#toggle-folders-btn');
    const sidebar = document.querySelector('.sidebar');
    const rightSidebar = document.querySelector('.right-sidebar');

    toggleFilesBtn.addEventListener('click', () => {
      applyLeftSidebar(sidebar.classList.contains('collapsed') ? 'files' : 'hidden');
    });

    toggleFoldersBtn.addEventListener('click', () => {
      rightSidebar.classList.toggle('collapsed');
      const collapsed = rightSidebar.classList.contains('collapsed');
      localStorage.setItem('clawie-folders-collapsed', collapsed);
    });

    if (localStorage.getItem('clawie-files-collapsed') === 'true') {
      applyLeftSidebar('hidden');
    }
    if (localStorage.getItem('clawie-folders-collapsed') === 'false') {
      rightSidebar.classList.remove('collapsed');
    } else {
      rightSidebar.classList.add('collapsed');
    }



    // AUTOMATIONS FLOW BUILDER INTERACTIVE CONTROLLER
    const flowNodesList = document.querySelector('#nodes-layer');
    const autoTriggerName = document.querySelector('#auto-trigger-name');
    const autoTriggerBody = document.querySelector('#auto-trigger-body');
    const autoBtnClear = document.querySelector('#auto-btn-clear');
    const autoBtnSave = document.querySelector('#auto-btn-save');

    let actionNodeCounter = 1;
    let currentZoom = 1.0;
    let panX = 0;
    let panY = 0;

    // Helper: Append Action Node
    window.appendActionNode = function(type, value = '', customTitle = '', value2 = '') {
      actionNodeCounter++;
      const currentId = `action-node-${actionNodeCounter}`;
      
      // Node HTML
      const node = document.createElement('div');
      node.className = `flow-node action-node ${type}-node`;
      node.id = currentId;

      // Layout cascade (auto-calculate coordinate based on node count to lay out horizontally)
      const existingNodes = flowNodesList.querySelectorAll('.flow-node');
      const count = Array.from(existingNodes).filter(n => !n.classList.contains('sticky-note')).length;
      const left = 50 + count * 310;
      const top = 120;
      node.style.left = `${left}px`;
      node.style.top = `${top}px`;
      node.style.position = 'absolute';

      let icon = '🤖';
      let title = customTitle || 'Clawie AI Agent';
      let label = 'ACTION (AI RUNNER)';
      let labelColor = '#3b82f6';
      let bodyHtml = '';

      if (type === 'ai-agent') {
        icon = '🤖';
        title = customTitle || 'Clawie AI Agent';
        label = 'ACTION (AI RUNNER)';
        labelColor = '#3b82f6';
        bodyHtml = `
          <label>AI Prompt Goal</label>
          <textarea rows="2" placeholder="Explain the goal for the agent..." class="auto-node-val">${value || 'Audits code changes and fixes quality warnings.'}</textarea>
        `;
      } else if (type === 'simple-agent') {
        icon = '🧠';
        title = customTitle || 'Create Simple Agent';
        label = 'ACTION (CUSTOM AGENT)';
        labelColor = '#8b5cf6';
        bodyHtml = `
          <label>Agent Name / Persona</label>
          <input type="text" placeholder="e.g. Support Helper Agent" class="auto-node-val" value="${value || 'Support Helper Agent'}">
          <label>System Instructions</label>
          <textarea rows="2" placeholder="Instructions for the agent..." class="auto-node-val-2">${value2 || 'You are a helpful customer support agent for Clawie. Be polite and concise.'}</textarea>
        `;
      } else if (type === 'email') {
        icon = '📧';
        title = customTitle || 'Answer Email';
        label = 'ACTION (EMAIL AUTO-RESPONDER)';
        labelColor = '#ea580c';
        bodyHtml = `
          <label>Email Filter (e.g. subject:support)</label>
          <input type="text" placeholder="e.g. subject:support" class="auto-node-val" value="${value || 'subject:support'}">
          <label>Response Template & AI Instructions</label>
          <textarea rows="2" placeholder="Draft rules for responding..." class="auto-node-val-2">${value2 || 'Draft a polite response answering the customer\'s technical query.'}</textarea>
        `;
      } else if (type === 'summarize') {
        icon = '📝';
        title = customTitle || 'Summarize Text';
        label = 'ACTION (TEXT SUMMARIZATION)';
        labelColor = '#06b6d4';
        bodyHtml = `
          <label>Summary Length & Focus</label>
          <input type="text" placeholder="e.g. 3 bullet points" class="auto-node-val" value="${value || '3 concise bullet points outlining key requests'}">
          <label>Input Source</label>
          <select class="auto-node-val-select" style="width: 100%; padding: 0.4rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary); margin-top: 0.25rem;">
            <option value="trigger-output" ${value2 === 'trigger-output' ? 'selected' : ''}>Output from previous node</option>
            <option value="email-body" ${value2 === 'email-body' ? 'selected' : ''}>Raw Email Body</option>
            <option value="file-content" ${value2 === 'file-content' ? 'selected' : ''}>File Contents</option>
          </select>
        `;
      } else if (type === 'slack') {
        icon = '💬';
        title = customTitle || 'Draft Slack Message';
        label = 'ACTION (SLACK INTEG)';
        labelColor = '#ec4899';
        bodyHtml = `
          <label>Target Channel</label>
          <input type="text" placeholder="e.g. #support-alerts" class="auto-node-val" value="${value || '#support-alerts'}">
          <label>Slack Message Template</label>
          <textarea rows="2" placeholder="Draft slack message..." class="auto-node-val-2">${value2 || '📢 *New Support Alert!* Info: {summarize.output}'}</textarea>
        `;
      } else if (type === 'http') {
        icon = '🌐';
        title = customTitle || 'API Request';
        label = 'ACTION (REST API)';
        labelColor = '#38bdf8';
        bodyHtml = `
          <label>Request Method & URL</label>
          <div style="display: flex; gap: 0.5rem; margin-bottom: 0.25rem;">
            <select class="auto-node-val-select" style="width: auto; padding: 0.4rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary);">
              <option>POST</option>
              <option>GET</option>
              <option>PUT</option>
            </select>
            <input type="text" placeholder="https://api.example.com/v1/alert" class="auto-node-val" style="flex: 1;" value="${value || 'https://api.example.com/v1/alert'}">
          </div>
          <label>Headers (JSON)</label>
          <input type="text" placeholder='{"Content-Type": "application/json"}' class="auto-node-val-2" value='{"Content-Type": "application/json"}'>
        `;
      } else if (type === 'nested') {
        icon = '📦';
        title = customTitle || 'Nested Flow';
        label = 'ACTION (SUB-WORKFLOW)';
        labelColor = '#fb7185';
        bodyHtml = `
          <label>Select Target Flow</label>
          <select class="auto-node-val-select" style="width: 100%; padding: 0.4rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary);">
            <option value="commit-sync">Daily Commit Sync</option>
            <option value="code-fix">Code Guard Auto-Fix</option>
            <option value="notifications">Broadcaster System</option>
          </select>
          <label>Pass Input Data</label>
          <input type="text" class="auto-node-val" value="${value || '{trigger.data}'}">
        `;
      } else if (type === 'routing') {
        icon = '🔀';
        title = customTitle || 'Routing Guard';
        label = 'ACTION (CONDITIONAL)';
        labelColor = '#fbbf24';
        bodyHtml = `
          <label>Check Condition</label>
          <div style="display: flex; gap: 0.5rem; margin-bottom: 0.25rem;">
            <input type="text" placeholder="Variable" class="auto-node-val" style="width: 40%;" value="${value || '{agent.exit_code}'}">
            <select class="auto-node-val-select" style="width: auto; padding: 0.4rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); color: var(--text-primary);">
              <option value="eq">equals</option>
              <option value="ne">not equals</option>
              <option value="contains">contains</option>
            </select>
            <input type="text" placeholder="Value" class="auto-node-val-2" style="width: 40%;" value="${value2 || '0'}">
          </div>
        `;
      } else if (type === 'iterator') {
        icon = '🔄';
        title = customTitle || 'Batch Iterator';
        label = 'ACTION (LOOP)';
        labelColor = '#34d399';
        bodyHtml = `
          <label>Input Items Array</label>
          <input type="text" placeholder="e.g. {trigger.changed_files}" class="auto-node-val" value="${value || '{trigger.changed_files}'}">
          <label>Batch Size (Parallel execution)</label>
          <input type="number" class="auto-node-val-2" style="width: 80px;" value="${value2 || '1'}">
        `;
      } else if (type === 'bash') {
        icon = '💻';
        title = customTitle || 'Execute Shell Script';
        label = 'ACTION (SHELL COMMAND)';
        labelColor = '#10b981';
        bodyHtml = `
          <label>Bash Command</label>
          <input type="text" placeholder="e.g. cargo test, npm test" class="auto-node-val" value="${value || 'cargo test'}">
        `;
      } else if (type === 'notify') {
        icon = '✉️';
        title = customTitle || 'Send Notification';
        label = 'ACTION (NOTIFICATION)';
        labelColor = '#f59e0b';
        bodyHtml = `
          <label>Notification Message</label>
          <input type="text" placeholder="e.g. Workflow complete!" class="auto-node-val" value="${value || 'Automation workflow executed successfully!'}">
        `;
      }

      node.innerHTML = `
        <div class="node-header">
          <div class="node-icon" style="background: rgba(255,255,255,0.03); color: ${labelColor};">${icon}</div>
          <div class="node-title-wrap">
            <span class="node-label" style="color: ${labelColor};">${label}</span>
            <strong class="node-name">${title}</strong>
          </div>
          <button class="node-remove-btn" type="button" onclick="removeActionNode('${currentId}')">&times;</button>
        </div>
        <div class="node-body">
          ${bodyHtml}
          
          <!-- Expandable Fail-safe & Settings -->
          <details class="node-settings-details" style="margin-top: 0.5rem; font-size: 0.7rem; border-top: 1px dashed var(--border); padding-top: 0.5rem;">
            <summary style="cursor: pointer; color: var(--text-muted); user-select: none;">⚙️ Fail-safe Guards & Settings</summary>
            <div style="margin-top: 0.35rem; display: flex; flex-direction: column; gap: 0.25rem; padding-left: 0.5rem;">
              <label style="display: flex; align-items: center; gap: 0.35rem; color: var(--text-muted);">
                <input type="checkbox" class="node-opt-retry" style="margin: 0;"> Auto-retry on failure (up to 3 times)
              </label>
              <label style="display: flex; align-items: center; gap: 0.35rem; color: var(--text-muted);">
                <input type="checkbox" class="node-opt-continue" style="margin: 0;"> Continue workflow on error
              </label>
            </div>
          </details>

          <!-- Node Simulation & Payload Inspector -->
          <div class="node-simulator" style="margin-top: 0.5rem; display: flex; flex-direction: column; gap: 0.25rem; border-top: 1px dashed var(--border); padding-top: 0.5rem;">
            <div style="display: flex; justify-content: space-between; align-items: center;">
              <span style="font-size: 0.7rem; color: var(--text-muted);">🔬 Payload Inspector</span>
              <button class="node-sim-btn" type="button" style="padding: 0.15rem 0.4rem; font-size: 0.65rem; background: var(--bg-main); border: 1px solid var(--border); border-radius: var(--radius-sm); cursor: pointer; color: var(--text-primary); transition: all 0.2s;" onclick="simulateNode('${currentId}')">▶️ Simulate Node</button>
            </div>
            <div class="node-inspector-payload" style="display: none; background: rgba(0,0,0,0.2); border: 1px solid var(--border); border-radius: var(--radius-sm); padding: 0.4rem; font-family: monospace; font-size: 0.65rem; color: #10b981; max-height: 100px; overflow-y: auto; margin-top: 0.25rem;">
            </div>
          </div>
        </div>
      `;

      flowNodesList.appendChild(node);
      
      initDraggable(node);
      addPorts(node, true, true);
      setupNodeClick(node);
      
      redrawConnections();
    };

    // Helper: Remove action node
    window.removeActionNode = function(nodeId) {
      const node = document.getElementById(nodeId);
      if (node) node.remove();
      redrawConnections();
    };

    // Helper: Add connection ports (bullets) to a node
    window.addPorts = function(node, hasInput, hasOutput) {
      if (hasInput && !node.querySelector('.input-port')) {
        const inputPort = document.createElement('div');
        inputPort.className = 'node-port input-port';
        node.appendChild(inputPort);
      }
      if (hasOutput && !node.querySelector('.output-port')) {
        const outputPort = document.createElement('div');
        outputPort.className = 'node-port output-port';
        node.appendChild(outputPort);
      }
    };

    // Helper: Setup click to open configuration drawer
    window.setupNodeClick = function(node) {
      node.addEventListener('click', (e) => {
        if (e.target.closest('.node-sim-btn') || e.target.closest('.node-remove-btn') || e.target.closest('.node-settings-details') || e.target.closest('input') || e.target.closest('textarea') || e.target.closest('select')) {
          return;
        }
        openNodeDrawer(node.id);
      });
    };

    // Helper: Initialize dragging for a node
    let activeDragNode = null;
    let dragStartX = 0;
    let dragStartY = 0;
    let nodeStartX = 0;
    let nodeStartY = 0;

    window.initDraggable = function(node) {
      const header = node.querySelector('.node-header');
      if (!header) return;
      header.style.cursor = 'move';
      header.addEventListener('mousedown', (e) => {
        if (e.target.closest('.node-remove-btn')) return;
        activeDragNode = node;
        dragStartX = e.clientX;
        dragStartY = e.clientY;
        nodeStartX = parseInt(node.style.left) || 0;
        nodeStartY = parseInt(node.style.top) || 0;
        node.style.zIndex = 100;
        e.preventDefault();
      });
    };

    // Mouse Move listener for node drag & canvas pan
    let isPanning = false;
    let panStartX = 0;
    let panStartY = 0;

    document.addEventListener('mousemove', (e) => {
      if (activeDragNode) {
        const dx = (e.clientX - dragStartX) / currentZoom;
        const dy = (e.clientY - dragStartY) / currentZoom;
        activeDragNode.style.left = `${nodeStartX + dx}px`;
        activeDragNode.style.top = `${nodeStartY + dy}px`;
        redrawConnections();
      } else if (isPanning) {
        panX = e.clientX - panStartX;
        panY = e.clientY - panStartY;
        updateCanvasTransform();
      }
    });

    document.addEventListener('mouseup', () => {
      if (activeDragNode) {
        activeDragNode.style.zIndex = 2;
        activeDragNode = null;
      }
      if (isPanning) {
        isPanning = false;
        document.getElementById('canvas-viewport').style.cursor = 'grab';
      }
    });

    // Panning bindings on viewport background
    setTimeout(() => {
      const gridOverlay = document.getElementById('canvas-grid-overlay');
      if (gridOverlay) {
        gridOverlay.addEventListener('mousedown', (e) => {
          isPanning = true;
          panStartX = e.clientX - panX;
          panStartY = e.clientY - panY;
          document.getElementById('canvas-viewport').style.cursor = 'grabbing';
        });
      }
      
      const viewport = document.getElementById('canvas-viewport');
      if (viewport) {
        viewport.addEventListener('wheel', (e) => {
          e.preventDefault();
          const zoomFactor = 0.05;
          const amount = e.deltaY < 0 ? zoomFactor : -zoomFactor;
          adjustZoom(amount);
        }, { passive: false });
      }
    }, 500);

    // Zoom handlers
    window.adjustZoom = function(amount) {
      currentZoom = Math.min(Math.max(currentZoom + amount, 0.4), 1.8);
      updateCanvasTransform();
    };

    window.resetZoom = function() {
      currentZoom = 1.0;
      panX = 0;
      panY = 0;
      updateCanvasTransform();
    };

    window.updateCanvasTransform = function() {
      const nodesLayer = document.getElementById('nodes-layer');
      const connectionSvg = document.getElementById('connection-svg');
      if (nodesLayer) nodesLayer.style.transform = `translate(${panX}px, ${panY}px) scale(${currentZoom})`;
      if (connectionSvg) connectionSvg.style.transform = `translate(${panX}px, ${panY}px) scale(${currentZoom})`;
    };

    // SVG S-Curve Path Calculator
    window.drawCurve = function(x1, y1, x2, y2) {
      const ctrlX1 = x1 + 100;
      const ctrlY1 = y1;
      const ctrlX2 = x2 - 100;
      const ctrlY2 = y2;
      return `M ${x1} ${y1} C ${ctrlX1} ${ctrlY1}, ${ctrlX2} ${ctrlY2}, ${x2} ${y2}`;
    };

    // Redraw SVG connections between adjacent nodes in flowNodesList
    window.redrawConnections = function() {
      const svg = document.getElementById('connection-svg');
      if (!svg) return;
      svg.innerHTML = '';
      
      const nodes = Array.from(flowNodesList.querySelectorAll('.flow-node'));
      if (nodes.length < 2) return;
      
      for (let i = 0; i < nodes.length - 1; i++) {
        const nodeA = nodes[i];
        const nodeB = nodes[i+1];
        
        // Skip sticky notes in paths
        if (nodeA.classList.contains('sticky-note') || nodeB.classList.contains('sticky-note')) {
          continue;
        }
        
        const x1 = parseInt(nodeA.style.left) + 260; // Node Width is 260px
        const y1 = parseInt(nodeA.style.top) + 35;  // Middle of header
        
        const x2 = parseInt(nodeB.style.left);
        const y2 = parseInt(nodeB.style.top) + 35;
        
        const path = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        const d = drawCurve(x1, y1, x2, y2);
        path.setAttribute('d', d);
        path.setAttribute('stroke', 'var(--border)');
        path.setAttribute('stroke-width', '3');
        path.setAttribute('fill', 'none');
        path.setAttribute('class', 'connection-path');
        svg.appendChild(path);
      }
    };

    // Configuration drawer controls
    let activeConfigNodeId = null;

    window.openNodeDrawer = function(nodeId) {
      activeConfigNodeId = nodeId;
      const node = document.getElementById(nodeId);
      const title = node.querySelector('.node-name').textContent;
      const body = node.querySelector('.node-body');
      
      document.getElementById('drawer-node-title').innerHTML = `⚙️ Configure ${title}`;
      
      const drawerBody = document.getElementById('drawer-node-body');
      drawerBody.innerHTML = '';
      
      const inputs = body.querySelectorAll('input, textarea, select');
      inputs.forEach(input => {
        if (input.closest('.node-simulator') || input.closest('.node-settings-details')) return;
        
        const labelText = input.previousElementSibling ? input.previousElementSibling.textContent : '';
        const wrapper = document.createElement('div');
        wrapper.className = 'drawer-field-wrap';
        wrapper.innerHTML = `<label>${labelText}</label>`;
        
        const clonedInput = input.cloneNode(true);
        clonedInput.value = input.value;
        clonedInput.dataset.targetClass = Array.from(input.classList).join('.');
        
        wrapper.appendChild(clonedInput);
        drawerBody.appendChild(wrapper);
      });
      
      document.getElementById('node-config-drawer').style.right = '0';
    };

    window.closeDrawer = function() {
      document.getElementById('node-config-drawer').style.right = '-400px';
      activeConfigNodeId = null;
    };

    window.saveDrawerSettings = function() {
      if (!activeConfigNodeId) return;
      const node = document.getElementById(activeConfigNodeId);
      const body = node.querySelector('.node-body');
      const drawerBody = document.getElementById('drawer-node-body');
      
      const drawerInputs = drawerBody.querySelectorAll('input, textarea, select');
      drawerInputs.forEach(dInput => {
        const targetClass = dInput.dataset.targetClass;
        const targetInput = body.querySelector(`.${targetClass}`);
        if (targetInput) {
          targetInput.value = dInput.value;
        }
      });
      
      setStatus('Node configurations saved', 'saved');
      if (window.logAutomationEvent) {
        const title = node.querySelector('.node-name')?.textContent || 'Node';
        window.logAutomationEvent(`Configured settings for node: ${title}`);
      }
      closeDrawer();
    };

    // Helper: Append Sticky Note
    window.appendStickyNote = function() {
      actionNodeCounter++;
      const currentId = `sticky-note-${actionNodeCounter}`;
      
      const note = document.createElement('div');
      note.className = 'flow-node sticky-note';
      note.id = currentId;
      note.style.position = 'absolute';
      note.style.left = '150px';
      note.style.top = '280px';
      note.style.width = '200px';
      note.style.background = '#fef08a';
      note.style.color = '#1e293b';
      note.style.padding = '0.75rem';
      note.style.borderRadius = 'var(--radius-sm)';
      note.style.boxShadow = 'var(--panel-shadow)';
      note.style.border = '1px solid #fde047';
      note.style.zIndex = 10;
      
      note.innerHTML = `
        <div style="display: flex; justify-content: space-between; align-items: center; border-bottom: 1px dashed rgba(0,0,0,0.1); padding-bottom: 0.25rem; margin-bottom: 0.5rem; font-size: 0.65rem; color: #64748b;">
          <strong>📌 NOTE</strong>
          <button style="background: none; border: none; font-size: 1rem; color: #64748b; cursor: pointer;" onclick="document.getElementById('${currentId}').remove()">&times;</button>
        </div>
        <textarea style="width: 100%; border: none; background: transparent; resize: none; font-size: 0.75rem; color: #1e293b; outline: none;" rows="3" placeholder="Type notes here..."></textarea>
      `;
      
      flowNodesList.appendChild(note);
      initDraggable(note);
    };

    // Set Trigger Type
    window.setTriggerType = function(type) {
      if (type === 'file') {
        autoTriggerName.textContent = 'On File Save';
        autoTriggerBody.innerHTML = `
          <label>File Glob Path Match</label>
          <input type="text" value="**/*.rs" placeholder="e.g. **/*.rs, **/*.py" id="auto-input-trigger-glob">
        `;
      } else if (type === 'cron') {
        autoTriggerName.textContent = 'Cron Schedule';
        autoTriggerBody.innerHTML = `
          <label>Cron Expression</label>
          <input type="text" value="*/30 * * * *" placeholder="e.g. */15 * * * *" id="auto-input-trigger-cron">
        `;
      } else if (type === 'git') {
        autoTriggerName.textContent = 'Git Pre-commit';
        autoTriggerBody.innerHTML = `
          <label>Git Hook Stage</label>
          <input type="text" value="pre-commit" readonly id="auto-input-trigger-git">
        `;
      } else if (type === 'webhook') {
        autoTriggerName.textContent = 'Webhook Listener';
        autoTriggerBody.innerHTML = `
          <label>Webhook URL (Endpoint path)</label>
          <input type="text" value="/webhooks/clawie-receive" readonly id="auto-input-trigger-webhook">
          <div style="font-size: 0.68rem; color: var(--text-muted); margin-top: 0.25rem;">Triggers when POST request is sent to http://127.0.0.1:port/webhooks/clawie-receive</div>
        `;
      }
    };

    // Bind Tools Trigger clicks
    document.querySelector('#tool-trigger-file').addEventListener('click', () => setTriggerType('file'));
    document.querySelector('#tool-trigger-cron').addEventListener('click', () => setTriggerType('cron'));
    document.querySelector('#tool-trigger-git').addEventListener('click', () => setTriggerType('git'));
    document.querySelector('#tool-trigger-webhook').addEventListener('click', () => setTriggerType('webhook'));

    // Bind Tools Action clicks
    document.querySelector('#tool-action-agent').addEventListener('click', () => appendActionNode('ai-agent'));
    document.querySelector('#tool-action-custom-agent').addEventListener('click', () => appendActionNode('simple-agent'));
    document.querySelector('#tool-action-email').addEventListener('click', () => appendActionNode('email'));
    document.querySelector('#tool-action-summarize').addEventListener('click', () => appendActionNode('summarize'));
    document.querySelector('#tool-action-slack').addEventListener('click', () => appendActionNode('slack'));
    document.querySelector('#tool-action-http').addEventListener('click', () => appendActionNode('http'));
    document.querySelector('#tool-action-nested').addEventListener('click', () => appendActionNode('nested'));
    document.querySelector('#tool-action-routing').addEventListener('click', () => appendActionNode('routing'));
    document.querySelector('#tool-action-iterator').addEventListener('click', () => appendActionNode('iterator'));
    document.querySelector('#tool-action-bash').addEventListener('click', () => appendActionNode('bash'));
    document.querySelector('#tool-action-notify').addEventListener('click', () => appendActionNode('notify'));
    document.querySelector('#tool-action-sticky').addEventListener('click', () => appendStickyNote());

    // Bind Clear button
    autoBtnClear.addEventListener('click', () => {
      const trigger = document.getElementById('trigger-node-main');
      const nodes = Array.from(flowNodesList.children);
      nodes.forEach(node => {
        if (node !== trigger) {
          node.remove();
        }
      });
      
      setTriggerType('file');
      resetZoom();
      redrawConnections();
      setStatus('Automation canvas reset', 'saved');
    });

    // Preset Templates Loader (Phase A: real Run once works for AI + notify steps)
    function setManualTrigger() {
      setTriggerType('file');
      autoTriggerName.textContent = 'Manual Run';
      const body = document.getElementById('auto-trigger-body');
      if (body) {
        body.innerHTML = '<label>Manual</label><div style="font-size:0.72rem;color:var(--text-muted);">Click <strong>Run once</strong> to execute this workflow with the real Clawie agent.</div>';
      }
    }

    document.querySelector('#tpl-manual-task')?.addEventListener('click', () => {
      autoBtnClear.click();
      document.getElementById('auto-workflow-id').value = '';
      document.getElementById('auto-workflow-name').value = 'Manual Task';
      document.getElementById('auto-workflow-title').textContent = 'Manual Task';
      setManualTrigger();
      appendActionNode(
        'ai-agent',
        'You are Clawie running a one-shot automation. Summarize the current workspace health (build/test risks) and list the top 5 concrete next actions as short bullets.',
        'Clawie Task Agent'
      );
      appendActionNode('notify', 'Manual task completed.', 'Emit Alert Notification');
      setStatus('Loaded "Manual Task" template — click Run once', 'saved');
    });

    document.querySelector('#tpl-code-guard')?.addEventListener('click', () => {
      autoBtnClear.click();
      document.getElementById('auto-workflow-id').value = '';
      document.getElementById('auto-workflow-name').value = 'Code Guard';
      document.getElementById('auto-workflow-title').textContent = 'Code Guard';
      setManualTrigger();
      appendActionNode(
        'ai-agent',
        'You are a code auditor for this repository. Review the project for code quality risks, missing tests, and style issues. Output: (1) severity-ranked findings, (2) files to touch, (3) a short fix plan. Do not invent file paths that do not exist.',
        'Clawie Code Auditor'
      );
      appendActionNode(
        'ai-agent',
        'Based on the previous audit findings, propose the safest minimal patches as a checklist. Prefer small, lean changes.',
        'Clawie Fix Planner'
      );
      appendActionNode('notify', 'Code Guard audit finished.', 'Emit Alert Notification');
      setStatus('Loaded "Code Guard" template — click Run once', 'saved');
    });

    document.querySelector('#tpl-auto-sync')?.addEventListener('click', () => {
      autoBtnClear.click();
      document.getElementById('auto-workflow-name').value = 'Daily Commit Sync';
      setTriggerType('git');
      appendActionNode('ai-agent', 'Analyze git status and staged/unstaged changes. Generate a conventional commit message and a short summary of risk.', 'Clawie Commit Summarizer');
      appendActionNode('notify', 'Commit description generated.', 'Emit Alert Notification');
      setStatus('Loaded "Daily Commit Sync" template', 'saved');
    });

    document.querySelector('#tpl-cron-runner')?.addEventListener('click', () => {
      autoBtnClear.click();
      document.getElementById('auto-workflow-name').value = 'Cron Runner';
      setTriggerType('cron');
      const cronInput = document.querySelector('#auto-input-trigger-cron');
      if (cronInput) cronInput.value = '0 9 * * *';
      appendActionNode(
        'ai-agent',
        'Morning automation: list important repo todos for today based on recent changes and open risks. Keep under 10 bullets.',
        'Scheduled Agent Task'
      );
      appendActionNode('notify', 'Daily automation completed.', 'Emit Alert Notification');
      setStatus('Loaded "Cron Runner" template (run once manually for now)', 'saved');
    });

    // Save Button Dropdown Toggle
    const saveDropdown = document.querySelector('#workflow-save-dropdown');
    autoBtnSave.addEventListener('click', (e) => {
      e.stopPropagation();
      const isVisible = saveDropdown.style.display === 'block';
      saveDropdown.style.display = isVisible ? 'none' : 'block';
    });

    // Close dropdown on click outside
    document.addEventListener('click', () => {
      if (saveDropdown) saveDropdown.style.display = 'none';
    });

    // Extract workflow JSON representation
    window.getWorkflowObject = function() {
      const triggerType = autoTriggerName.textContent;
      let triggerVal = '';
      const globInput = document.getElementById('auto-input-trigger-glob');
      const cronInput = document.getElementById('auto-input-trigger-cron');
      const gitInput = document.getElementById('auto-input-trigger-git');
      const webhookInput = document.getElementById('auto-input-trigger-webhook');
      if (globInput) triggerVal = globInput.value;
      else if (cronInput) triggerVal = cronInput.value;
      else if (gitInput) triggerVal = gitInput.value;
      else if (webhookInput) triggerVal = webhookInput.value;

      const nodes = Array.from(flowNodesList.querySelectorAll('.flow-node'));
      const actions = [];
      const stickyNotes = [];

      nodes.forEach(n => {
        if (n.id === 'trigger-node-main') return;
        
        if (n.classList.contains('sticky-note')) {
          const textarea = n.querySelector('textarea');
          stickyNotes.push({
            id: n.id,
            text: textarea ? textarea.value : '',
            left: n.style.left,
            top: n.style.top
          });
          return;
        }

        const title = n.querySelector('.node-name').textContent;
        const type = Array.from(n.classList).find(c => c.endsWith('-node'))?.replace('-node', '') || 'unknown';
        
        // Find input values
        const inputs = Array.from(n.querySelectorAll('.auto-node-val, .auto-node-val-2, .auto-node-val-select'));
        const values = inputs.map(inp => inp.value);
        
        const optRetry = n.querySelector('.node-opt-retry')?.checked || false;
        const optContinue = n.querySelector('.node-opt-continue')?.checked || false;

        actions.push({
          id: n.id,
          type: type,
          title: title,
          values: values,
          settings: {
            retryOnFailure: optRetry,
            continueOnError: optContinue
          },
          left: n.style.left,
          top: n.style.top
        });
      });

      const idInput = document.getElementById('auto-workflow-id');
      const nameInput = document.getElementById('auto-workflow-name');
      return {
        id: (idInput && idInput.value) || undefined,
        name: (nameInput && nameInput.value.trim()) || 'Untitled workflow',
        trigger: {
          type: triggerType,
          value: triggerVal
        },
        actions: actions,
        stickyNotes: stickyNotes,
        zoom: currentZoom,
        panX: panX,
        panY: panY
      };
    };

    window.getWorkflowJson = function() {
      return JSON.stringify(window.getWorkflowObject(), null, 2);
    };

    function chatAuthPayload() {
      return {
        provider: typeof selectedProvider !== 'undefined' ? selectedProvider : undefined,
        model: typeof selectedModel !== 'undefined' ? selectedModel : undefined,
        openai_api_key: localStorage.getItem('clawie-openai-key') || '',
        anthropic_api_key: localStorage.getItem('clawie-anthropic-key') || '',
        gemini_api_key: localStorage.getItem('clawie-gemini-key') || '',
        xai_api_key: localStorage.getItem('clawie-xai-key') || '',
        kimi_api_key: localStorage.getItem('clawie-kimi-key') || '',
        openrouter_api_key: settingsOpenRouterKey?.value.trim() || '',
        nous_api_key: settingsNousKey?.value.trim() || '',
        openai_base_url: localStorage.getItem('clawie-openai-url') || '',
        gemini_base_url: localStorage.getItem('clawie-gemini-url') || '',
        xai_base_url: localStorage.getItem('clawie-xai-url') || '',
        kimi_base_url: localStorage.getItem('clawie-kimi-url') || '',
        lean_mode: typeof selectedLeanMode !== 'undefined' ? selectedLeanMode : undefined,
        max_turns: typeof selectedMaxTurns !== 'undefined' ? selectedMaxTurns : undefined,
        token_budget: typeof selectedTokenBudget !== 'undefined' ? selectedTokenBudget : undefined
      };
    }

    function clearNodeRunStyles() {
      document.querySelectorAll('.flow-node').forEach(n => {
        n.style.outline = '';
        n.style.boxShadow = '';
      });
    }

    function applyNodeRunStatus(steps) {
      clearNodeRunStyles();
      (steps || []).forEach(step => {
        if (!step.node_id || step.node_id === 'trigger') {
          const t = document.getElementById('trigger-node-main');
          if (t) {
            t.style.outline = step.status === 'success' ? '2px solid #10b981' : '2px solid #ef4444';
          }
          return;
        }
        const el = document.getElementById(step.node_id);
        if (!el) return;
        if (step.status === 'success') {
          el.style.outline = '2px solid #10b981';
          el.style.boxShadow = '0 0 0 4px rgba(16,185,129,0.15)';
        } else if (step.status === 'failed') {
          el.style.outline = '2px solid #ef4444';
          el.style.boxShadow = '0 0 0 4px rgba(239,68,68,0.15)';
        } else if (step.status === 'running') {
          el.style.outline = '2px solid #f59e0b';
        }
      });
    }

    async function refreshWorkflowList() {
      const list = document.getElementById('auto-workflow-list');
      if (!list) return;
      try {
        const res = await fetch('/automations');
        const data = await res.json();
        if (!res.ok || !data.ok) throw new Error(data.error || 'list failed');
        const workflows = data.workflows || [];
        if (!workflows.length) {
          list.innerHTML = '<span class="hint" style="font-size: 0.72rem;">No saved workflows yet. Click Save.</span>';
          return;
        }
        list.innerHTML = workflows.map(wf => `
          <div class="tool-item" data-wf-id="${wf.id}" style="cursor: pointer; padding: 0.45rem 0.5rem;">
            <div style="flex: 1; min-width: 0;">
              <strong style="font-size: 0.75rem; display: block; overflow: hidden; text-overflow: ellipsis;">${escapeHtml(wf.name || 'Untitled')}</strong>
              <span style="font-size: 0.65rem;">${wf.action_count || 0} steps · ${escapeHtml(wf.id)}</span>
            </div>
            <button type="button" class="wf-delete-btn" data-id="${wf.id}" title="Delete" style="background: none; border: none; color: var(--text-muted); cursor: pointer; font-size: 0.9rem;">×</button>
          </div>
        `).join('');
        list.querySelectorAll('[data-wf-id]').forEach(row => {
          row.addEventListener('click', async (e) => {
            if (e.target.closest('.wf-delete-btn')) return;
            await loadWorkflowById(row.getAttribute('data-wf-id'));
          });
        });
        list.querySelectorAll('.wf-delete-btn').forEach(btn => {
          btn.addEventListener('click', async (e) => {
            e.stopPropagation();
            const id = btn.getAttribute('data-id');
            if (!confirm('Delete this workflow?')) return;
            await fetch('/automations/delete', {
              method: 'POST',
              headers: {'Content-Type': 'application/json'},
              body: JSON.stringify({ id })
            });
            const current = document.getElementById('auto-workflow-id')?.value;
            if (current === id) {
              document.getElementById('auto-workflow-id').value = '';
            }
            await refreshWorkflowList();
            setStatus('Workflow deleted', 'saved');
          });
        });
      } catch (err) {
        list.innerHTML = `<span class="hint" style="font-size: 0.72rem; color: #f87171;">${escapeHtml(err.message)}</span>`;
      }
    }

    function escapeHtml(str) {
      return String(str || '')
        .replace(/&/g, '&amp;')
        .replace(/</g, '&lt;')
        .replace(/>/g, '&gt;')
        .replace(/"/g, '&quot;');
    }

    async function refreshRunHistory(workflowId) {
      const box = document.getElementById('auto-run-history');
      const detail = document.getElementById('auto-run-detail');
      if (!box) return;
      try {
        const q = workflowId ? `?workflow_id=${encodeURIComponent(workflowId)}` : '';
        const res = await fetch('/automations/runs' + q);
        const data = await res.json();
        if (!res.ok || !data.ok) throw new Error(data.error || 'runs failed');
        const runs = data.runs || [];
        if (!runs.length) {
          box.innerHTML = '<span class="hint" style="font-size: 0.72rem;">No runs yet. Click Run once.</span>';
          if (detail) detail.style.display = 'none';
          return;
        }
        box.innerHTML = runs.slice(0, 12).map(run => {
          const ok = run.status === 'success';
          const when = run.started_at || '';
          return `<button type="button" class="run-history-item" data-run='${escapeHtml(JSON.stringify(run))}' style="text-align: left; background: var(--bg-main); border: 1px solid var(--border); border-radius: 8px; padding: 0.4rem 0.5rem; cursor: pointer; color: var(--text-primary);">
            <strong style="font-size: 0.72rem; color: ${ok ? '#10b981' : '#f87171'};">${ok ? '✓' : '✗'} ${escapeHtml(run.workflow_name || 'run')}</strong>
            <div style="font-size: 0.62rem; color: var(--text-muted);">${escapeHtml(String(when))} · ${(run.steps||[]).length} steps</div>
          </button>`;
        }).join('');
        box.querySelectorAll('.run-history-item').forEach(btn => {
          btn.addEventListener('click', () => {
            try {
              const run = JSON.parse(btn.getAttribute('data-run'));
              showRunDetail(run);
            } catch (_) {}
          });
        });
      } catch (err) {
        box.innerHTML = `<span class="hint" style="font-size: 0.72rem;">${escapeHtml(err.message)}</span>`;
      }
    }

    function showRunDetail(run) {
      const detail = document.getElementById('auto-run-detail');
      if (!detail) return;
      applyNodeRunStatus(run.steps || []);
      const lines = (run.steps || []).map(s => {
        const mark = s.status === 'success' ? '✓' : '✗';
        const body = s.error || s.output || '';
        return `${mark} ${s.title}\n${body}`.trim();
      });
      detail.style.display = 'block';
      detail.textContent = `Run ${run.id} · ${run.status}\n\n` + lines.join('\n\n');
    }

    async function saveWorkflowToServer() {
      const wf = window.getWorkflowObject();
      setStatus('Saving workflow…', 'uploading');
      const res = await fetch('/automations/save', {
        method: 'POST',
        headers: {'Content-Type': 'application/json'},
        body: JSON.stringify({
          id: wf.id || null,
          name: wf.name,
          workflow: wf
        })
      });
      const data = await res.json();
      if (!res.ok || !data.ok) throw new Error(data.error || 'save failed');
      const saved = data.workflow || {};
      if (saved.id) document.getElementById('auto-workflow-id').value = saved.id;
      if (saved.name) document.getElementById('auto-workflow-name').value = saved.name;
      document.getElementById('auto-workflow-title').textContent = saved.name || 'Automation Flow';
      localStorage.setItem('clawie-saved-workflow', JSON.stringify(saved));
      await refreshWorkflowList();
      await refreshRunHistory(saved.id);
      setStatus('Workflow saved to ~/.claw/automations', 'saved');
      if (window.logAutomationEvent) window.logAutomationEvent(`Saved workflow ${saved.name || saved.id}`);
      return saved;
    }

    async function loadWorkflowById(id) {
      setStatus('Loading workflow…', 'thinking');
      const res = await fetch('/automations/get?id=' + encodeURIComponent(id));
      const data = await res.json();
      if (!res.ok || !data.ok) throw new Error(data.error || 'load failed');
      applyWorkflowObject(data.workflow);
      setStatus('Workflow loaded', 'saved');
      await refreshRunHistory(id);
    }

    function applyWorkflowObject(wf) {
      if (!wf) return;
      document.getElementById('auto-workflow-id').value = wf.id || '';
      document.getElementById('auto-workflow-name').value = wf.name || 'Untitled workflow';
      document.getElementById('auto-workflow-title').textContent = wf.name || 'Automation Flow';
      // Reset canvas nodes except trigger, then rebuild from saved actions.
      Array.from(flowNodesList.querySelectorAll('.flow-node')).forEach(n => {
        if (n.id !== 'trigger-node-main') n.remove();
      });
      const triggerType = (wf.trigger && wf.trigger.type) || 'Manual Run';
      const triggerVal = (wf.trigger && wf.trigger.value) || '';
      // Map common trigger labels
      if (/cron/i.test(triggerType)) {
        setTriggerType('cron');
        const cronInput = document.getElementById('auto-input-trigger-cron');
        if (cronInput) cronInput.value = triggerVal || '0 9 * * *';
      } else if (/git/i.test(triggerType)) {
        setTriggerType('git');
      } else if (/webhook/i.test(triggerType)) {
        setTriggerType('webhook');
      } else if (/file/i.test(triggerType) || /save/i.test(triggerType)) {
        setTriggerType('file');
        const globInput = document.getElementById('auto-input-trigger-glob');
        if (globInput) globInput.value = triggerVal || '**/*.{rs,ts,js,py}';
      } else {
        // Manual — use file trigger UI but label as Manual Run
        setTriggerType('file');
        autoTriggerName.textContent = 'Manual Run';
        const body = document.getElementById('auto-trigger-body');
        if (body) {
          body.innerHTML = '<label>Manual</label><div style="font-size:0.72rem;color:var(--text-muted);">Click <strong>Run once</strong> to execute this workflow.</div>';
        }
      }
      (wf.actions || []).forEach(action => {
        const type = action.type || 'ai-agent';
        const val = (action.values && action.values[0]) || '';
        const title = action.title || 'Action';
        appendActionNode(type, val, title);
        // Restore position if present
        const node = document.getElementById(action.id) || flowNodesList.querySelector('.flow-node:last-child');
        if (node && action.left) node.style.left = action.left;
        if (node && action.top) node.style.top = action.top;
        if (node && action.id) node.id = action.id;
        if (node && action.settings) {
          const r = node.querySelector('.node-opt-retry');
          const c = node.querySelector('.node-opt-continue');
          if (r) r.checked = !!action.settings.retryOnFailure;
          if (c) c.checked = !!action.settings.continueOnError;
        }
      });
      if (typeof drawConnections === 'function') drawConnections();
      clearNodeRunStyles();
    }

    async function runWorkflowOnce() {
      const btn = document.getElementById('auto-btn-run');
      if (btn) { btn.disabled = true; btn.textContent = 'Running…'; }
      clearNodeRunStyles();
      setStatus('Running automation (real Clawie agent)…', 'thinking');
      try {
        // Auto-save first so history has a stable workflow id.
        let wf = window.getWorkflowObject();
        try {
          const saved = await saveWorkflowToServer();
          wf = saved;
        } catch (_) {
          // Still allow unsaved canvas runs.
        }
        const res = await fetch('/automations/run', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            workflow: wf,
            ...chatAuthPayload()
          })
        });
        const data = await res.json();
        if (!res.ok || !data.ok) throw new Error(data.error || 'run failed');
        const run = data.run;
        applyNodeRunStatus(run.steps || []);
        showRunDetail(run);
        await refreshRunHistory(run.workflow_id);
        if (window.logAutomationEvent) {
          window.logAutomationEvent(`Run ${run.status}: ${run.workflow_name} (${(run.steps||[]).length} steps)`);
        }
        setStatus(run.status === 'success' ? 'Automation finished successfully' : 'Automation finished with errors', run.status === 'success' ? 'saved' : 'error');
      } catch (err) {
        setStatus(err.message || 'Run failed', 'error');
      } finally {
        if (btn) { btn.disabled = false; btn.textContent = '▶ Run once'; }
      }
    }

    // Save in browser cache
    document.querySelector('#btn-save-clawie').addEventListener('click', () => {
      const workflowData = getWorkflowJson();
      localStorage.setItem('clawie-saved-workflow', workflowData);
      setStatus('Workflow cached in browser localStorage', 'saved');
      if (window.logAutomationEvent) window.logAutomationEvent('Workflow cached in browser');
    });

    document.getElementById('auto-btn-save-server')?.addEventListener('click', async () => {
      try { await saveWorkflowToServer(); } catch (e) { setStatus(e.message, 'error'); }
    });
    document.getElementById('auto-btn-run')?.addEventListener('click', () => { runWorkflowOnce(); });
    document.getElementById('auto-btn-new')?.addEventListener('click', () => {
      document.getElementById('auto-workflow-id').value = '';
      document.getElementById('auto-workflow-name').value = 'Untitled workflow';
      document.getElementById('auto-workflow-title').textContent = 'Automation Flow';
      document.getElementById('auto-btn-clear')?.click();
      clearNodeRunStyles();
      // Manual default
      if (typeof setTriggerType === 'function') {
        setTriggerType('file');
        autoTriggerName.textContent = 'Manual Run';
        const body = document.getElementById('auto-trigger-body');
        if (body) {
          body.innerHTML = '<label>Manual</label><div style="font-size:0.72rem;color:var(--text-muted);">Click <strong>Run once</strong> to execute this workflow.</div>';
        }
      }
      setStatus('New blank workflow', 'saved');
    });

    // Save as JSON Action (Open custom modal)
    const savePathModal = document.querySelector('#save-path-modal');
    const savePathInput = document.querySelector('#save-path-input');

    document.querySelector('#btn-save-json').addEventListener('click', () => {
      document.querySelector('#modal-workspace-path').textContent = locationPath.value || '/Users/horatiubudai';
      savePathModal.hidden = false;
      savePathInput.focus();
    });

    // Modal Cancel Handlers
    const closeSaveModal = () => {
      savePathModal.hidden = true;
    };
    document.querySelector('#save-path-cancel').addEventListener('click', closeSaveModal);
    document.querySelector('#save-path-cancel-x').addEventListener('click', closeSaveModal);

    // Modal Save Confirm Handler
    document.querySelector('#save-destination-select').addEventListener('change', (e) => {
      document.querySelector('#save-workspace-options').style.display = e.target.value === 'workspace' ? 'block' : 'none';
    });

    document.querySelector('#save-path-confirm').addEventListener('click', async () => {
      const dest = document.querySelector('#save-destination-select').value;
      const workflowData = getWorkflowJson();

      if (dest === 'downloads') {
        const blob = new Blob([workflowData], {type: 'application/json'});
        const url = URL.createObjectURL(blob);
        const a = document.createElement('a');
        a.href = url;
        a.download = 'workflow.json';
        a.click();
        URL.revokeObjectURL(url);
        
        setStatus('Workflow successfully downloaded!', 'saved');
        if (window.logAutomationEvent) window.logAutomationEvent('Workflow successfully saved as JSON file to Downloads');
        closeSaveModal();
        return;
      }
      
      const filename = savePathInput.value.trim() || 'workflow.json';
      
      try {
        setStatus('Saving workflow to JSON file...', 'uploading');
        const response = await fetch('/upload', {
          method: 'POST',
          headers: {'Content-Type': 'application/json'},
          body: JSON.stringify({
            directory: locationPath.value,
            filename: filename,
            content: workflowData
          })
        });
        const result = await response.json();
        if (!response.ok || !result.ok) throw new Error(result.error || 'Upload failed');
        
        setStatus(`Workflow successfully saved to ${filename}!`, 'saved');
        if (window.logAutomationEvent) window.logAutomationEvent(`Workflow successfully saved as JSON file: ${filename}`);
        closeSaveModal();
      } catch (error) {
        setStatus(`Failed to save JSON: ${error.message}`, 'error');
      }
    });

    // Node Simulator Logic
    // Log automation execution event helper
    window.logAutomationEvent = function(message) {
      const now = Date.now();
      localStorage.setItem('clawie-last-automation-activity', String(now));
      
      const logs = JSON.parse(localStorage.getItem('clawie-automation-logs') || '[]');
      const oneHourAgo = now - 3600000;
      const cleanLogs = logs.filter(item => item.timestamp > oneHourAgo);
      
      cleanLogs.push({
        timestamp: now,
        message: message
      });
      
      localStorage.setItem('clawie-automation-logs', JSON.stringify(cleanLogs));
      
      if (typeof refreshInstances === 'function' && !document.querySelector('#instance-page').hidden) {
        refreshInstances();
      }
    };

    window.simulateNode = function(nodeId) {
      const node = document.getElementById(nodeId);
      if (!node) return;
      const simBtn = node.querySelector('.node-sim-btn');
      const inspector = node.querySelector('.node-inspector-payload');
      
      const originalText = simBtn.innerHTML;
      simBtn.innerHTML = '⏳ Simulating...';
      simBtn.disabled = true;
      
      const nodeNameElement = node.querySelector('.node-name');
      const nodeName = nodeNameElement ? nodeNameElement.textContent : 'Node';
      if (window.logAutomationEvent) window.logAutomationEvent(`Simulation started for node: ${nodeName}`);

      const paths = document.querySelectorAll('.connection-path');
      paths.forEach(p => p.classList.add('simulating'));
      
      setTimeout(() => {
        simBtn.innerHTML = '✅ Done';
        inspector.style.display = 'block';
        
        let mockOutput = {};
        
        if (node.classList.contains('ai-agent-node')) {
          mockOutput = {
            "status": "success",
            "findings": 0,
            "actions_taken": "Audited local files. No security compliance issues found.",
            "output_tokens": 348
          };
        } else if (node.classList.contains('simple-agent-node')) {
          mockOutput = {
            "agent_id": "agent_" + Math.floor(Math.random() * 1000),
            "status": "active",
            "persona": "Customer Support Helper",
            "instructions_applied": true
          };
        } else if (node.classList.contains('email-node')) {
          mockOutput = {
            "email_id": "msg_938127",
            "status": "draft_created",
            "to": "customer@example.com",
            "draft_body": "Hello! Thank you for reaching out. We have received your request..."
          };
        } else if (node.classList.contains('summarize-node')) {
          mockOutput = {
            "source_type": "trigger-output",
            "bullet_points": [
              "User is requesting technical documentation access",
              "Action: Email responder agent initiated",
              "Severity: Normal"
            ]
          };
        } else if (node.classList.contains('slack-node')) {
          mockOutput = {
            "channel": "#support-alerts",
            "delivered": true,
            "timestamp": new Date().toISOString()
          };
        } else if (node.classList.contains('http-node')) {
          mockOutput = {
            "response_code": 200,
            "response_body": {
              "ok": true,
              "message": "API call completed successfully."
            }
          };
        } else if (node.classList.contains('nested-node')) {
          mockOutput = {
            "sub_workflow_id": "wf_daily_sync",
            "status": "triggered_async",
            "execution_id": "exec_847192"
          };
        } else if (node.classList.contains('routing-node')) {
          mockOutput = {
            "evaluated_condition": "{agent.exit_code} == 0",
            "result": true,
            "routed_branch": "success"
          };
        } else if (node.classList.contains('iterator-node')) {
          mockOutput = {
            "loop_count": 3,
            "active_item": "src/main.rs",
            "status": "iterating"
          };
        } else {
          mockOutput = {
            "exit_code": 0,
            "stdout": "Command completed successfully."
          };
        }
        
        inspector.innerHTML = `<strong>Input:</strong> { ... }<br><strong>Output:</strong> ${JSON.stringify(mockOutput, null, 2)}`;
        if (window.logAutomationEvent) window.logAutomationEvent(`Node ${nodeName} simulation completed. Output: ${JSON.stringify(mockOutput)}`);

        setTimeout(() => {
          simBtn.innerHTML = originalText;
          simBtn.disabled = false;
        }, 1500);
      }, 800);
    };

    // Easter egg mode disabled - builder remains fully active
  </script>
</body>
</html>"##;

const WEB_APP_MANIFEST: &str = r##"{
  "name": "Clawie Workspace",
  "short_name": "Clawie",
  "description": "A local browser workspace for Clawie coding sessions.",
  "start_url": "/",
  "scope": "/",
  "display": "standalone",
  "background_color": "#09090b",
  "theme_color": "#f97316",
  "icons": [
    {
      "src": "/icon.svg?v=shrimp",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}"##;

const WEB_APP_ICON_SVG: &str = include_str!("clawie-icon.svg");

const SERVICE_WORKER_JS: &str = r##"self.addEventListener('install', event => {
  self.skipWaiting();
});

self.addEventListener('activate', event => {
  event.waitUntil(
    caches.keys()
      .then(keys => Promise.all(keys.filter(key => key.startsWith('clawie-webui-')).map(key => caches.delete(key))))
      .then(() => self.registration.unregister())
      .then(() => self.clients.matchAll())
      .then(clients => Promise.all(clients.map(client => client.navigate(client.url))))
  );
});
"##;

#[cfg(test)]
mod tests {
    use super::{
        clawie_mascot_png, clean_api_key, compact_web_session, host_is_loopback,
        integration_workspace, list_automations, list_code_files, load_workspace_files,
        normalize_provider, provider_default_base_url, record_web_chat_turn,
        redact_settings_secrets, resolve_output_directory, response_includes_modification,
        safe_automation_id, safe_filename, safe_relative_path, save_automation,
        save_workspace_files, web_session_id, SaveRequest, WEB_UI_HTML,
    };
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn code_home_uses_live_clawie_fields_and_integrated_mascot() {
        assert!(WEB_UI_HTML.contains("<title>Clawie Session · Workspace</title>"));
        assert!(WEB_UI_HTML.contains("Workspace · <strong>Clawie Session</strong>"));
        assert!(WEB_UI_HTML.contains("\n                Clawie Session\n"));
        assert!(WEB_UI_HTML.contains("What’s up next, Horatiu?"));
        assert!(WEB_UI_HTML.contains("Live data from this Clawie coding session"));
        assert!(WEB_UI_HTML.contains("id=\"home-tokens\""));
        assert!(WEB_UI_HTML.contains("id=\"home-files\""));
        assert!(WEB_UI_HTML.contains("src=\"/clawie-mascot.png\""));
        assert!(WEB_UI_HTML.contains("image-rendering: pixelated"));
        assert!(WEB_UI_HTML.contains("data-scene=\"idle\""));
        assert!(WEB_UI_HTML.contains("mascot-book"));
        assert!(WEB_UI_HTML.contains("mascot-ball"));
        assert!(WEB_UI_HTML.contains("id=\"mascot-scene-select\""));
        assert!(WEB_UI_HTML.contains("value=\"coding\""));
        assert!(WEB_UI_HTML.contains("@keyframes mascot-code"));
        assert!(WEB_UI_HTML.contains("setMascotScene"));
        assert!(WEB_UI_HTML.contains("composerMascot?.classList.toggle('is-working'"));
        assert!(WEB_UI_HTML.contains("codeWorkspaceSplit?.classList.add('has-open-file'"));
    }

    #[test]
    fn clarification_ui_supports_keyboard_choices_and_custom_answers() {
        assert!(WEB_UI_HTML.contains("className = 'clarification-card'"));
        assert!(WEB_UI_HTML.contains("['ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight']"));
        assert!(WEB_UI_HTML.contains("Type a different answer…"));
        assert!(WEB_UI_HTML.contains("waiting for your answer"));
        assert!(WEB_UI_HTML.contains("original_message"));
    }

    #[test]
    fn webui_offers_compact_and_keeps_the_same_session() {
        assert!(WEB_UI_HTML.contains("Context is nearly full"));
        assert!(WEB_UI_HTML.contains("action.textContent = '/compact'"));
        assert!(WEB_UI_HTML.contains("session_id: webChatSessionId"));

        let session_id = web_session_id(None);
        for index in 0..4 {
            record_web_chat_turn(
                &session_id,
                &format!("user message {index}"),
                &format!("assistant message {index}"),
            )
            .expect("turn should be recorded");
        }
        let (removed, kept) = compact_web_session(&session_id).expect("session should compact");
        assert!(removed > 0);
        assert!(kept >= 2);
        assert_eq!(web_session_id(Some(&session_id)), session_id);
    }

    #[test]
    fn webui_offers_testing_after_a_real_code_edit() {
        assert!(WEB_UI_HTML.contains("Do you want me to test this modification now?"));
        assert!(WEB_UI_HTML.contains("Run recommended tests"));
        assert!(WEB_UI_HTML.contains("Run the full test suite"));
        assert!(WEB_UI_HTML.contains("Skip for now"));
        assert!(response_includes_modification(&serde_json::json!({
            "tool_uses": [{"name": "edit_file"}]
        })));
        assert!(!response_includes_modification(&serde_json::json!({
            "tool_uses": [{"name": "read_file"}]
        })));
    }

    #[test]
    fn web_icons_use_the_shared_pixel_shrimp() {
        assert!(super::WEB_UI_HTML.contains("href=\"/icon.svg?v=shrimp\""));
        assert!(super::WEB_APP_MANIFEST.contains("\"src\": \"/icon.svg?v=shrimp\""));
        assert!(super::WEB_APP_ICON_SVG.contains("#ed702d"));
        assert!(super::WEB_APP_ICON_SVG.contains("#1d1d1f"));
        assert!(!super::WEB_APP_ICON_SVG.contains("🦐"));
    }

    #[test]
    fn mascot_asset_is_a_png() {
        let mascot = clawie_mascot_png();
        assert!(mascot.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
    }

    #[test]
    fn provider_catalog_ui_supports_openrouter_and_nous() {
        assert!(WEB_UI_HTML.contains("<option value=\"openrouter\">OpenRouter</option>"));
        assert!(WEB_UI_HTML.contains("<option value=\"nous\">Nous Research</option>"));
        assert!(WEB_UI_HTML.contains("id=\"settings-load-models-btn\""));
        assert!(WEB_UI_HTML.contains("fetch('/api/provider-models'"));
        assert!(WEB_UI_HTML.contains("OPENROUTER_API_KEY"));
        assert!(WEB_UI_HTML.contains("NOUS_API_KEY"));
    }

    #[test]
    fn webui_exposes_github_and_vercel_connections() {
        for expected in [
            "id=\"github-connect-btn\"",
            "id=\"github-push-btn\"",
            "id=\"vercel-connect-btn\"",
            "id=\"vercel-preview-btn\"",
            "id=\"vercel-production-btn\"",
            "fetch('/api/developer-connections/status'",
            "'/api/developer-connections/github/push'",
            "'/api/developer-connections/vercel/deploy'",
            "Uncommitted changes are not included",
            "This can update the live site",
        ] {
            assert!(WEB_UI_HTML.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn developer_connections_require_an_existing_absolute_workspace() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("clawie-connections-{nonce}"));
        fs::create_dir_all(&root).expect("temp workspace");
        let resolved = integration_workspace(&root, root.to_str().expect("absolute temp path"))
            .expect("workspace should resolve");
        assert_eq!(resolved, root.canonicalize().expect("canonical temp path"));
        assert!(integration_workspace(&root, "relative/workspace").is_err());
        assert!(integration_workspace(
            &root,
            root.join("missing").to_str().expect("missing absolute path")
        )
        .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn webui_keeps_its_model_synced_with_terminal_settings() {
        assert!(WEB_UI_HTML.contains("setInterval(refreshTerminalConnection, 2000)"));
        assert!(WEB_UI_HTML.contains("result.model !== selectedModel"));
        assert!(WEB_UI_HTML.contains("localStorage.setItem('clawie-model-setting', selectedModel)"));
    }

    #[test]
    fn provider_catalogs_use_official_fixed_endpoints() {
        assert_eq!(normalize_provider("OpenRouter"), "openrouter");
        assert_eq!(normalize_provider("Nous Research"), "nous");
        assert_eq!(
            provider_default_base_url("openrouter"),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            provider_default_base_url("nous"),
            Some("https://inference-api.nousresearch.com/v1")
        );
    }

    #[test]
    fn rejects_paths_outside_the_documents_workspace() {
        assert!(safe_filename("../secret.txt").is_err());
        assert!(safe_filename("folder/code.rs").is_err());
        assert!(safe_filename("code.rs").is_ok());
    }

    #[test]
    fn accepts_nested_upload_paths_without_escape_segments() {
        assert_eq!(
            safe_relative_path("src/main.rs").expect("nested path"),
            Path::new("src").join("main.rs")
        );
        assert!(safe_relative_path("../secret.txt").is_err());
        assert!(safe_relative_path("src/../secret.txt").is_err());
        assert!(safe_relative_path("/tmp/secret.txt").is_err());
        assert!(safe_relative_path("").is_err());
    }

    #[test]
    fn ignores_placeholder_api_keys_from_webui_settings() {
        assert_eq!(clean_api_key(Some("dummy")), None);
        assert_eq!(clean_api_key(Some("test-dummy-key")), None);
        assert_eq!(clean_api_key(Some("  ")), None);
        assert_eq!(clean_api_key(Some("sk-real")), Some("sk-real"));
    }

    #[test]
    fn automation_ids_are_sanitized() {
        assert!(safe_automation_id("wf_123").is_ok());
        assert!(safe_automation_id("../etc").is_err());
        assert!(safe_automation_id("").is_err());
    }

    #[test]
    fn saves_and_lists_automations() {
        let original = std::env::var_os("CLAW_CONFIG_HOME");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("clawie-auto-{nonce}"));
        fs::create_dir_all(&root).expect("temp root");
        std::env::set_var("CLAW_CONFIG_HOME", &root);

        let saved = save_automation(
            None,
            Some("Code Guard"),
            serde_json::json!({
                "trigger": {"type": "Manual Run", "value": ""},
                "actions": [{"id": "a1", "type": "ai-agent", "title": "Audit", "values": ["review code"]}]
            }),
        )
        .expect("save automation");
        assert_eq!(saved["name"], "Code Guard");
        assert!(saved["id"].as_str().unwrap().starts_with("wf_"));

        let listed = list_automations().expect("list");
        assert!(listed.iter().any(|w| w["name"] == "Code Guard"));

        match original {
            Some(v) => std::env::set_var("CLAW_CONFIG_HOME", v),
            None => std::env::remove_var("CLAW_CONFIG_HOME"),
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn saves_code_and_improvements_as_separate_files() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("clawie-webui-{nonce}"));
        let payload = SaveRequest {
            directory: root.display().to_string(),
            filename: "demo.rs".to_string(),
            code: "fn main() {}\n".to_string(),
            improvements: "Add a test.".to_string(),
        };

        let (code_path, notes_path) =
            save_workspace_files(&root, &payload).expect("save workspace files");

        assert_eq!(
            fs::read_to_string(code_path).expect("read code"),
            payload.code
        );
        assert!(fs::read_to_string(notes_path)
            .expect("read notes")
            .contains("Add a test."));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lists_and_reopens_created_code_files() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("clawie-webui-list-{nonce}"));
        let payload = SaveRequest {
            directory: root.display().to_string(),
            filename: "main.py".to_string(),
            code: "print('created')\n".to_string(),
            improvements: "Add argument parsing.".to_string(),
        };
        save_workspace_files(&root, &payload).expect("save workspace files");

        assert_eq!(list_code_files(&root).expect("list files"), vec!["main.py"]);
        let (code, improvements) =
            load_workspace_files(&root, "main.py").expect("load workspace file");
        assert_eq!(code, payload.code);
        assert_eq!(improvements, payload.improvements);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn accepts_absolute_save_locations_and_rejects_relative_ones() {
        let default = std::env::temp_dir().join("clawie-default");
        let custom = std::env::temp_dir().join("clawie-custom");

        assert_eq!(
            resolve_output_directory(&default, "").expect("default directory"),
            default
        );
        assert_eq!(
            resolve_output_directory(&default, custom.to_str().expect("custom path"))
                .expect("absolute directory"),
            custom
        );
        assert!(resolve_output_directory(&default, "relative/folder").is_err());
    }

    #[test]
    fn loopback_host_header_is_required() {
        assert!(host_is_loopback("GET / HTTP/1.1\r\nHost: 127.0.0.1:4242"));
        assert!(host_is_loopback("Host: localhost"));
        assert!(host_is_loopback("Host: [::1]:4242"));
        assert!(!host_is_loopback("Host: example.com"));
        assert!(!host_is_loopback("GET / HTTP/1.1"));
    }

    #[test]
    fn settings_payload_redacts_api_keys() {
        let redacted = redact_settings_secrets(serde_json::json!({
            "provider": "xai",
            "OPENAI_API_KEY": "sk-secret",
            "OPENROUTER_API_KEY": "sk-or-secret",
            "NOUS_API_KEY": "nous-secret",
            "XAI_API_KEY": "",
            "model": "grok-3"
        }));
        assert_eq!(redacted["provider"], "xai");
        assert_eq!(redacted["model"], "grok-3");
        assert!(redacted.get("OPENAI_API_KEY").is_none());
        assert_eq!(redacted["OPENAI_API_KEY_configured"], true);
        assert_eq!(redacted["OPENROUTER_API_KEY_configured"], true);
        assert_eq!(redacted["NOUS_API_KEY_configured"], true);
        assert_eq!(redacted["XAI_API_KEY_configured"], false);
    }

    #[test]
    fn lists_and_reopens_nested_code_files() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("clawie-webui-nested-{nonce}"));
        let payload = SaveRequest {
            directory: root.display().to_string(),
            filename: "src/app.rs".to_string(),
            code: "fn main() {}\n".to_string(),
            improvements: "Add clap.".to_string(),
        };
        save_workspace_files(&root, &payload).expect("save nested file");
        let listed = list_code_files(&root).expect("list files");
        assert!(listed.contains(&"src/app.rs".to_string()));
        let (code, improvements) =
            load_workspace_files(&root, "src/app.rs").expect("load nested file");
        assert_eq!(code, payload.code);
        assert_eq!(improvements, payload.improvements);
        let _ = fs::remove_dir_all(root);
    }
}
