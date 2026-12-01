pub mod agent;
mod commands;
mod files;
mod git;
mod history;
mod trust;
pub mod hooks;
mod job;
pub mod memory;
mod notify;
pub mod session;
mod theme;
mod transcript;
mod tray;
mod update;
mod store;
mod usage;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager as _, State, WindowEvent};

use agent::Agent;
use session::{Manager, SessionInfo};

struct App {
    manager: Arc<Manager>,
    hooks_error: Mutex<Option<String>>,
    trust: trust::Trust,
    /// 動いているセッションがあるときにウィンドウを閉じたら、トレイに隠れるか（false なら終了してよいか聞く）。設定で変わる
    close_to_tray: AtomicBool,
}

#[derive(Serialize)]
struct Config {
    shell: String,
    hook_port: Option<u16>,
    hooks_error: Option<String>,
    hooks_settings: String,
}

#[tauri::command]
fn get_config(state: State<'_, App>) -> Config {
    Config {
        shell: state.manager.shell.program.clone(),
        hook_port: state.manager.hook.as_ref().map(|h| h.port),
        hooks_error: state.hooks_error.lock().unwrap().clone(),
        hooks_settings: state.manager.hooks_settings.to_string_lossy().into_owned(),
    }
}

#[tauri::command]
fn mintty_config(state: State<'_, App>) -> theme::Mintty {
    theme::load(&state.manager.shell.program)
}

#[tauri::command]
fn list_sessions(state: State<'_, App>) -> Vec<SessionInfo> {
    state.manager.all().iter().map(|s| s.info()).collect()
}

#[tauri::command]
fn create_session(
    app: AppHandle,
    state: State<'_, App>,
    name: String,
    cwd: String,
    agent: Agent,
    resume: bool,
    resume_id: Option<String>,
    args: Option<String>,
) -> Result<SessionInfo, String> {
    state.manager.create(&app, name, cwd, agent, resume, resume_id.as_deref(), args.as_deref().unwrap_or(""))
}

#[tauri::command(async)]
fn switch_agent(app: AppHandle, state: State<'_, App>, id: String, agent: Agent, args: Option<String>) -> Result<SessionInfo, String> {
    state.manager.switch_agent(&app, &id, agent, args.as_deref().unwrap_or(""))
}

#[tauri::command(async)]
fn past_conversations(cwd: String) -> Vec<history::Past> {
    history::list(&cwd, hooks::home_dir("CLAUDE_CONFIG_DIR", ".claude").as_deref(), hooks::home_dir("CODEX_HOME", ".codex").as_deref())
}

/// フォルダの過去の会話を、発言と返事の中身で探す
#[tauri::command(async)]
fn search_past_conversations(cwd: String, query: String) -> Vec<history::Hit> {
    history::search(&cwd, &query, hooks::home_dir("CLAUDE_CONFIG_DIR", ".claude").as_deref(), hooks::home_dir("CODEX_HOME", ".codex").as_deref())
}

fn session_root(state: &App, id: &str) -> Result<std::path::PathBuf, String> {
    Ok(std::path::PathBuf::from(&state.manager.get(id)?.cwd))
}

// async にしないコマンドは画面と同じスレッドで動き、終わるまで画面が固まる。
// git を呼ぶもの・ファイルを読むものは async にする（git.exe の起動はウイルス対策ソフトの検査で 1 秒ほどかかることがある）
#[tauri::command(async)]
fn list_dir(state: State<'_, App>, id: String, path: String) -> Result<Vec<files::Entry>, String> {
    files::list_dir(&session_root(&state, &id)?, &path)
}

#[tauri::command(async)]
fn read_file(state: State<'_, App>, id: String, path: String) -> Result<files::FileContent, String> {
    files::read_file(&session_root(&state, &id)?, &path)
}

#[tauri::command(async)]
fn find_files(state: State<'_, App>, id: String, query: String) -> Result<Vec<String>, String> {
    files::find_files(&session_root(&state, &id)?, &query)
}

#[tauri::command(async)]
fn reveal_path(state: State<'_, App>, id: String, path: String) -> Result<(), String> {
    files::reveal(&session_root(&state, &id)?, &path)
}

#[tauri::command(async)]
fn git_changes(state: State<'_, App>, id: String) -> Result<files::Changes, String> {
    let root = session_root(&state, &id)?;
    if !files::in_repo(&root) {
        return Ok(files::Changes::no_repo());
    }
    if !state.trust.contains(&root) {
        return Ok(files::Changes::untrusted());
    }
    Ok(files::changes(&git::git_program(&state.manager.shell.program), &root))
}

#[tauri::command(async)]
fn git_diff(state: State<'_, App>, id: String, path: String) -> Result<String, String> {
    let root = session_root(&state, &id)?;
    if !state.trust.contains(&root) {
        return Err("このフォルダは信頼していないので、Git の差分は表示しません".into());
    }
    files::diff(&git::git_program(&state.manager.shell.program), &root, &path)
}

#[tauri::command]
fn trust_folder(state: State<'_, App>, id: String) -> Result<(), String> {
    state.trust.add(&session_root(&state, &id)?)
}

#[tauri::command]
fn installed_agents() -> Vec<Agent> {
    agent::installed()
}

#[tauri::command(async)]
fn create_worktree(state: State<'_, App>, cwd: String, branch: String, base: Option<String>, name: Option<String>) -> Result<String, String> {
    let filled = |v: &Option<String>| v.as_deref().filter(|s| !s.trim().is_empty()).map(String::from);
    let place = git::WorktreePlace { base: filled(&base), name: filled(&name) };
    let dir = git::create_worktree(&git::git_program(&state.manager.shell.program), &cwd, &branch, &place)?;
    // 信頼したフォルダから作った worktree は、同じリポジトリなので信頼済みにする
    if state.trust.contains(std::path::Path::new(&cwd)) {
        state.trust.add(std::path::Path::new(&dir))?;
    }
    Ok(dir)
}

#[tauri::command]
fn session_heads(state: State<'_, App>) -> std::collections::HashMap<String, git::Head> {
    state
        .manager
        .all()
        .iter()
        .filter_map(|s| Some((s.id.clone(), git::head(std::path::Path::new(&s.cwd))?)))
        .collect()
}

/// 閉じたセッションの worktree を片付ける操作の前に、信頼したフォルダの worktree かを確かめる。
/// セッションはもう閉じているので、id ではなくフォルダで受け取る
fn worktree_root(state: &App, cwd: &str) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    let head = git::head(std::path::Path::new(cwd)).filter(|h| h.worktree).ok_or("worktree ではありません")?;
    let root = std::path::PathBuf::from(head.root);
    if !state.trust.contains(&root) {
        return Err("このフォルダは信頼していないので、Git の操作はしません".into());
    }
    let program = git::git_program(&state.manager.shell.program);
    if let Some(reason) = files::repo_filter(&program, &root) {
        return Err(reason);
    }
    Ok((program, root))
}

#[tauri::command(async)]
fn worktree_state(state: State<'_, App>, cwd: String) -> Result<git::WorktreeState, String> {
    let (program, root) = worktree_root(&state, &cwd)?;
    git::worktree_state(&program, &root)
}

#[tauri::command(async)]
fn merge_worktree(state: State<'_, App>, cwd: String) -> Result<(), String> {
    let (program, root) = worktree_root(&state, &cwd)?;
    git::merge_worktree(&program, &root)
}

#[tauri::command(async)]
fn remove_worktree(state: State<'_, App>, cwd: String, delete_branch: bool) -> Result<(), String> {
    let (program, root) = worktree_root(&state, &cwd)?;
    git::remove_worktree(&program, &root, delete_branch)
}

#[tauri::command]
fn notify(app: AppHandle, notifier: State<'_, notify::Notifier>, id: String, title: String, body: String, sound: String) -> Result<(), String> {
    notifier.show(&app, &id, &title, &body, &sound)
}

#[tauri::command]
fn notify_test(app: AppHandle, sound: String) -> Result<(), String> {
    notify::test(&app, &sound)
}

#[tauri::command]
fn attach_session(
    state: State<'_, App>,
    id: String,
    cols: u16,
    rows: u16,
    on_output: Channel<String>,
) -> Result<String, String> {
    state.manager.attach(&id, cols, rows, on_output)
}

#[tauri::command]
fn peek_sessions(state: State<'_, App>, lines: usize, known: std::collections::HashMap<String, u64>) -> Vec<session::Peek> {
    state.manager.peek(lines, &known)
}

#[tauri::command]
fn session_footer(state: State<'_, App>, id: String) -> Result<Vec<Vec<session::Span>>, String> {
    state.manager.footer(&id)
}

#[tauri::command]
fn session_tail(state: State<'_, App>, id: String, lines: usize) -> Result<Vec<Vec<session::Span>>, String> {
    state.manager.tail(&id, lines.min(200))
}

/// `agent` を渡すと、そのサブエージェントの会話を読む
// 引数はフロントから名前付きで届く値なので、構造体にまとめない
#[allow(clippy::too_many_arguments)]
#[tauri::command(async)]
fn read_transcript(
    state: State<'_, App>,
    id: String,
    path: Option<String>,
    offset: u64,
    limit: Option<usize>,
    agent: Option<String>,
    from: Option<u64>,
    tip: Option<String>,
) -> Result<transcript::Chunk, String> {
    let main = state.manager.transcript(&id)?;
    let target = match (&agent, main) {
        (Some(a), Some(m)) => Some(transcript::subagent_path(&m, a)?),
        (_, main) => main,
    };
    transcript::read(target, path, offset, limit, agent.is_some(), from, tip)
}

/// 画面の設定と一覧（~/.tower/settings.json）。まだ無ければ None
#[tauri::command(async)]
fn store_load() -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    store::load()
}

/// 設定の項目を書く（値が null の項目は消す）
#[tauri::command(async)]
fn store_set(entries: serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    store::set(entries)
}

/// 巻き戻して書き直した発言の組（Claude Code）
#[tauri::command(async)]
fn transcript_forks(state: State<'_, App>, id: String) -> Result<Vec<Vec<String>>, String> {
    Ok(state.manager.transcript(&id)?.map(|p| transcript::forks(&p)).unwrap_or_default())
}

/// 発言 prompt を通る前の枝を読む
#[tauri::command(async)]
fn read_transcript_fork(state: State<'_, App>, id: String, prompt: String) -> Result<transcript::Chunk, String> {
    let path = state.manager.transcript(&id)?.ok_or("会話の記録がまだありません")?;
    transcript::read_fork(&path, &prompt)
}

/// Codex で前のメッセージを書き直したあと、分かれた新しい記録を会話の記録にする。見つかれば true
/// Claude Code と Codex の使用制限（最後に見た値）
#[tauri::command(async)]
fn usage() -> usage::Usage {
    usage::read()
}

#[tauri::command(async)]
fn follow_codex_fork(app: AppHandle, state: State<'_, App>, id: String) -> Result<bool, String> {
    let Some(path) = state.manager.transcript(&id)? else { return Ok(false) };
    let Some(fork) = transcript::codex_fork(&path) else { return Ok(false) };
    state.manager.follow_fork(&app, &id, fork);
    Ok(true)
}

#[tauri::command]
fn set_close_to_tray(state: State<'_, App>, on: bool) {
    state.close_to_tray.store(on, Ordering::Relaxed);
}

/// セッションのフォルダとユーザーの、Claude Code のカスタムコマンドとスキル
#[tauri::command(async)]
fn list_commands(state: State<'_, App>, id: String) -> Result<Vec<commands::Command>, String> {
    let cwd = state.manager.get(&id)?.cwd.clone();
    let user = hooks::home_dir("CLAUDE_CONFIG_DIR", ".claude");
    Ok(commands::list(std::path::Path::new(&cwd), user.as_deref()))
}

#[tauri::command(async)]
fn list_subagents(state: State<'_, App>, id: String) -> Result<Vec<transcript::Subagent>, String> {
    Ok(state.manager.transcript(&id)?.map(|m| transcript::subagents(&m)).unwrap_or_default())
}

/// 画面に出た文章の中のリンクなので、エージェントやコマンドの出力が書いたものでもある。
/// file: や独自のスキームでほかのアプリを起動させないよう、Web のページだけを既定のブラウザで開く
#[tauri::command(async)]
fn open_link(url: String) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) || url.chars().any(char::is_control) {
        return Err(format!("Web のページ以外のリンクは開きません: {url}"));
    }
    tauri_plugin_opener::open_url(&url, None::<&str>).map_err(|e| format!("ブラウザで開けませんでした: {e}"))
}

#[tauri::command(async)]
fn list_shells(state: State<'_, App>, id: String) -> Result<Vec<transcript::Shell>, String> {
    Ok(state.manager.transcript(&id)?.map(|m| transcript::shells(&m)).unwrap_or_default())
}

#[tauri::command(async)]
fn read_shell_output(state: State<'_, App>, id: String, task: String) -> Result<transcript::ShellOutput, String> {
    let main = state.manager.transcript(&id)?.ok_or("会話の記録がまだありません")?;
    transcript::shell_output(&main, &task)
}

#[tauri::command]
fn rename_session(state: State<'_, App>, id: String, name: String) -> Result<(), String> {
    state.manager.rename(&id, &name)
}

#[tauri::command]
fn set_scrollback(state: State<'_, App>, lines: usize) {
    state.manager.set_scrollback(lines);
}

#[tauri::command]
fn write_session(state: State<'_, App>, id: String, data: String) -> Result<(), String> {
    state.manager.write(&id, &data)
}

#[tauri::command]
fn resize_session(state: State<'_, App>, id: String, cols: u16, rows: u16) -> Result<(), String> {
    state.manager.resize(&id, cols, rows)
}

#[tauri::command]
fn kill_session(state: State<'_, App>, id: String) -> Result<(), String> {
    state.manager.kill(&id)
}

/// xterm.js は画像を貼り付けられないので、クリップボードの画像を一時フォルダに保存し、その場所をエージェントに渡す
#[tauri::command]
fn save_pasted_image(bytes: Vec<u8>, mime: String) -> Result<String, String> {
    // Claude Code などが読める形式だけ受け付ける
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err(format!("この形式の画像は貼り付けられません（{mime}）")),
    };
    let dir = std::env::temp_dir().join("tower-images");
    std::fs::create_dir_all(&dir).map_err(|e| format!("画像を保存できませんでした: {e}"))?;
    let path = dir.join(format!("paste-{}.{ext}", session::now_ms()));
    std::fs::write(&path, bytes).map_err(|e| format!("画像を保存できませんでした: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// 発言に書かれた画像ファイル（貼り付けた画像は場所の文字で渡しているので、記録にも文字で残る）を、表示用の data URL にする
#[tauri::command(async)]
fn read_image(path: String) -> Result<String, String> {
    let p = std::path::Path::new(&path);
    let ext = p.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return Err("画像ではありません".into()),
    };
    if !p.is_absolute() {
        return Err("場所が絶対パスではありません".into());
    }
    let size = std::fs::metadata(p).map_err(|e| e.to_string())?.len();
    // 会話の表示が重くならないよう、スクリーンショットほどの大きさまで
    if size > 3 << 20 {
        return Err("画像が大きすぎます".into());
    }
    let bytes = std::fs::read(p).map_err(|e| e.to_string())?;
    Ok(format!("data:{mime};base64,{}", base64(&bytes)))
}

fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[tauri::command]
fn set_tray_waiting(app: AppHandle, count: usize) {
    tray::set_waiting(&app, count);
}

/// panic の内容と場所を panic.log に書き足す。
/// メインスレッド（WebView2 から呼ばれる処理の中）の panic はプロセスごと中断され（0xc0000409）、
/// Windows のイベントログには終了コードしか残らないため
fn log_panics(dir: std::path::PathBuf) {
    let path = dir.join("panic.log");
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let line = format!(
            "{} [{} {}] {}\n",
            session::now_ms(),
            env!("CARGO_PKG_VERSION"),
            thread.name().unwrap_or("?"),
            info.to_string().replace('\n', " / "),
        );
        // 書き足し続けて大きくならないよう、1 MB を超えたら作り直す
        let large = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20);
        let file = std::fs::OpenOptions::new().create(true).append(!large).write(true).truncate(large).open(&path);
        if let Ok(mut f) = file {
            let _ = std::io::Write::write_all(&mut f, line.as_bytes());
        }
        default(info);
    }));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    update::wait_previous();
    let launched = update::Launched::now();
    tauri::Builder::default()
        // 2 つ目の Tower を起動すると、セッションも hooks の受信口も別々になってしまうので、トレイにいる方を前に出す。
        // 新しい版をインストールしたあとなら、再起動を勧める
        .plugin(tauri_plugin_single_instance::init(move |app, _args, _cwd| update::on_second_instance(app, &launched)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            update::remove_old_binaries();
            let dir = app.path().app_data_dir()?;
            log_panics(dir.clone());
            usage::init(&dir, app.handle().clone());
            store::init(app.config().identifier.ends_with(".dev"));
            hooks::init_log(&dir);
            let settings_path = dir.join("hooks-settings.json");
            let mut hooks_error = None;
            if let Err(e) = hooks::write_settings(&settings_path) {
                hooks_error = Some(format!("hooks設定を書き込めませんでした: {e}"));
            }
            let agent_errors = hooks::write_agent_hooks();
            if !agent_errors.is_empty() {
                hooks_error = Some(agent_errors.join("\n"));
            }
            let bound = hooks::bind().map_err(|e| hooks_error = Some(e)).ok();
            let manager = Arc::new(Manager::new(settings_path, bound.as_ref().map(|(_, ep)| ep.clone())));
            if let Some((server, endpoint)) = bound {
                hooks::serve(server, endpoint, app.handle().clone(), manager.clone());
            }
            memory::start(app.handle().clone(), manager.clone());
            let trust = trust::Trust::load(dir.join("trusted-folders.json"));
            app.manage(App { manager, hooks_error: Mutex::new(hooks_error), trust, close_to_tray: AtomicBool::new(true) });
            app.manage(notify::Notifier::default());
            notify::init(app.handle());
            let state = app.state::<App>();
            let manager = state.manager.clone();
            tray::init(app.handle(), move || manager.has_live())?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // 動いているセッションがあるときは、設定に従ってトレイに隠れるか、終了してよいか聞く。無ければそのまま終了する
            if let WindowEvent::CloseRequested { api, .. } = event {
                let state = window.state::<App>();
                if state.manager.has_live() {
                    api.prevent_close();
                    if state.close_to_tray.load(Ordering::Relaxed) {
                        tray::hide_main(window.app_handle());
                    } else {
                        tray::quit_app(window.app_handle(), true);
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            list_commands,
            follow_codex_fork,
            usage,
            set_close_to_tray,
            set_tray_waiting,
            save_pasted_image,
            read_image,
            session_heads,
            worktree_state,
            merge_worktree,
            remove_worktree,
            get_config,
            mintty_config,
            list_sessions,
            create_session,
            create_worktree,
            installed_agents,
            switch_agent,
            list_dir,
            read_file,
            git_changes,
            find_files,
            reveal_path,
            git_diff,
            search_past_conversations,
            store_load,
            store_set,
            transcript_forks,
            read_transcript_fork,
            trust_folder,
            notify,
            notify_test,
            attach_session,
            peek_sessions,
            read_transcript,
            past_conversations,
            session_footer,
            session_tail,
            list_subagents,
            list_shells,
            read_shell_output,
            open_link,
            write_session,
            set_scrollback,
            rename_session,
            resize_session,
            kill_session
        ])
        .run(tauri::generate_context!())
        .expect("error while running Tower");
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_the_standard_encoding() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(super::base64(&[0xff, 0xfe, 0xfd]), "//79");
    }
}
