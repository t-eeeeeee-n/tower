//! コーディングエージェント（Claude Code / Codex / Copilot CLI / Antigravity CLI）の hooks を受け取るローカルHTTPサーバーと、
//! 各エージェント用の hooks 設定ファイルの生成。
//!
//! 受信口は起動のたびに OS が空けたポートで開き、ランダムなトークンと一緒に
//! セッションの環境変数（DASH_HOOK_PORT / DASH_HOOK_TOKEN）で渡す。
//! 固定ポートだと別のプログラムに先取りされて hooks の中身が流れる恐れがあり、
//! トークンが無いと Web ページなど他のプログラムから偽の状態を送り込まれるため。
//!
//! 設定ファイルにはポートもトークンも書かないので、複数の Tower で共有しても干渉せず、
//! Tower の外で起動したエージェント（環境変数が無い）では hooks は何もしない。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};
use tauri::{AppHandle, Runtime};

use crate::session::Manager;

/// 入力待ちとして扱う通知の種類。Claude Code と Copilot CLI の notification_type に共通する名前。
/// 種類の無い通知は入力待ちとみなす。
const WAITING_TYPES: &[&str] = &["permission_prompt", "elicitation_dialog"];

/// Claude Code が、指示待ちのまま一定時間（約 60 秒）たったときに出す通知。
/// 答えを求めているわけではないので入力待ちにはしない（終わった作業に入力待ちの印が付いてしまう）。
/// Stop が届かずに作業中のまま残ったセッションを、指示待ちに戻すのにだけ使う
const IDLE_TYPE: &str = "idle_prompt";

/// セッションに渡す受信口の情報
#[derive(Clone)]
pub struct Endpoint {
    pub port: u16,
    pub token: String,
}

/// bash で受信口に POST するコマンド。
/// hook の入力（コマンドやファイル内容を含む）は送らない。例外は入力待ちのメッセージ表示に使う notification と、
/// 会話の記録ファイルの場所を知るための SessionStart（中身は ID・パス・起動の種類・モデルなど。
/// Copilot CLI と Antigravity CLI は最初の指示も入る）。
/// Tower が落ちていてもエージェントの動作は止めない（--max-time と || true）。
fn post_bash(event: &str, with_body: bool) -> String {
    let (drain, body) = if with_body { ("", "--data-binary @-") } else { ("cat >/dev/null; ", "-d ''") };
    format!(
        "{drain}[ -n \"$DASH_HOOK_TOKEN\" ] && curl -s --max-time 1 -X POST \
         -H \"Authorization: Bearer $DASH_HOOK_TOKEN\" \
         \"http://127.0.0.1:$DASH_HOOK_PORT/hook/$DASH_SESSION_ID/{event}\" \
         {body} >/dev/null 2>&1 || true"
    )
}

/// PowerShell 版。Windows の Codex と Copilot CLI は hook を PowerShell で実行する。
/// 一重引用符を使わない（TOML のリテラル文字列に入れるため）。
fn post_powershell(event: &str, with_body: bool) -> String {
    let url = format!("http://127.0.0.1:$env:DASH_HOOK_PORT/hook/$env:DASH_SESSION_ID/{event}");
    let auth = "-H \"Authorization: Bearer $env:DASH_HOOK_TOKEN\"";
    if with_body {
        // PowerShell 5.1 は標準入力をコンソールの文字コード（日本語環境では CP932）で読み、
        // ネイティブコマンドへのパイプを ASCII で書くので、どちらも UTF-8 にする。
        // [Text.Encoding]::UTF8 だと先頭に BOM が付いて JSON として読めないので、BOM なしにする
        format!(
            "if ($env:DASH_HOOK_TOKEN) {{ $OutputEncoding = New-Object Text.UTF8Encoding $false; \
             (New-Object IO.StreamReader([Console]::OpenStandardInput(), $OutputEncoding)).ReadToEnd() | \
             curl.exe -s --max-time 1 -X POST {auth} --data-binary \"@-\" \"{url}\" | Out-Null }}"
        )
    } else {
        format!("if ($env:DASH_HOOK_TOKEN) {{ curl.exe -s --max-time 1 -X POST {auth} \"{url}\" | Out-Null }}")
    }
}

/// Claude Code 用。`claude --settings <path>` で渡すので ~/.claude/settings.json は書き換えない。
pub fn write_settings(path: &Path) -> std::io::Result<()> {
    const EVENTS: &[(&str, &str)] = &[
        ("SessionStart", "session_start"),
        ("UserPromptSubmit", "user_prompt_submit"),
        ("PreToolUse", "pre_tool_use"),
        ("Notification", "notification"),
        ("Stop", "stop"),
        ("SessionEnd", "session_end"),
    ];
    let mut hooks = serde_json::Map::new();
    for (name, slug) in EVENTS {
        let mut entry = json!({ "hooks": [{ "type": "command", "command": post_bash(slug, matches!(*slug, "notification" | "session_start")) }] });
        if *name == "PreToolUse" {
            entry["matcher"] = json!("*");
            // サブエージェントのツールの呼び出しにも届く（入力に agent_id が付く）。メインの応答が終わったあとに裏の
            // サブエージェントが動いても作業中へ戻さないよう、別のイベントとして送る。入力は送らず、ここで見分けるだけにする
            let pick = "input=$(cat); ev=pre_tool_use; case \"$input\" in *'\"agent_id\"'*) ev=subagent_tool;; esac; ";
            entry["hooks"][0]["command"] = json!(format!("{pick}{}", post_bash("$ev", false)));
        }
        hooks.insert((*name).to_string(), json!([entry]));
    }
    let user = home_dir("CLAUDE_CONFIG_DIR", ".claude").and_then(|d| std::fs::read(d.join("settings.json")).ok());
    let user_line = user.and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v.get("statusLine").cloned());
    let settings = json!({ "hooks": hooks, "statusLine": status_line(user_line) });
    write(path, &serde_json::to_vec_pretty(&settings)?)
}

/// 使用制限は Claude Code がステータスラインのコマンドにだけ渡すので、Tower のセッションではステータスラインを差し替える。
/// `--settings` の statusLine は利用者の設定より優先されるので、利用者のステータスラインのコマンドは
/// 同じ入力を渡してそのまま実行し、表示は変えない。入力に使用率があるときだけ受信口に送る
/// （送った入力のうち、使用率のほかの項目は Tower で捨てる）
fn status_line(user: Option<Value>) -> Value {
    let post = format!(
        "case \"$input\" in *'\"rate_limits\"'*) [ -n \"$DASH_HOOK_TOKEN\" ] && printf '%s' \"$input\" | \
         curl -s --max-time 1 -X POST -H \"Authorization: Bearer $DASH_HOOK_TOKEN\" \
         \"http://127.0.0.1:$DASH_HOOK_PORT/hook/$DASH_SESSION_ID/{STATUS_LINE}\" --data-binary @- >/dev/null 2>&1;; esac"
    );
    let mut line = user.filter(|u| u.get("type").and_then(Value::as_str) == Some("command")).unwrap_or_else(|| json!({ "type": "command" }));
    let theirs = line.get("command").and_then(Value::as_str).map(|c| format!("printf '%s' \"$input\" | {{ {c}\n}}"));
    line["command"] = json!(format!("input=$(cat); {post}{}", theirs.map(|t| format!("; {t}")).unwrap_or_default()));
    line
}

pub(crate) const STATUS_LINE: &str = "status_line";

/// Codex 用のプロファイル。`codex -p tower` で利用者の config.toml の上に重ねる。
/// PermissionRequest の入力には実行しようとしているコマンドが入るので、中身は送らない。
pub fn codex_profile() -> String {
    const EVENTS: &[(&str, &str)] = &[
        ("SessionStart", "session_start"),
        ("UserPromptSubmit", "user_prompt_submit"),
        ("PreToolUse", "pre_tool_use"),
        ("PermissionRequest", "notification"),
        ("Stop", "stop"),
        // 承認を断ったときや Esc で止めたときは Stop ではなく Interrupt になる
        ("Interrupt", "stop"),
        ("SessionEnd", "session_end"),
    ];
    let mut out = format!(
        "{CODEX_BEGIN}\n\
         # Tower の外で起動した codex では何もしない。初回は Codex の画面で信頼を承認すると、Tower に状態が表示される。\n"
    );
    for (name, slug) in EVENTS {
        // Codex は SessionEnd と Interrupt の timeout を 3 秒に切り詰めて毎回警告を出すので、最初から 3 秒にする
        let timeout = if matches!(*name, "SessionEnd" | "Interrupt") { 3 } else { 10 };
        out.push_str(&format!("\n[[hooks.{name}]]\n[[hooks.{name}.hooks]]\ntype = \"command\"\ntimeout = {timeout}\n"));
        // bash 版は '' を含むので、一重引用符を含められる複数行リテラル文字列にする
        // SessionEnd は、どの会話が終わったかを見るために中身も送る（Codex は書き直しで分かれた元の会話の終わりも知らせる）
        let with_body = matches!(*slug, "session_start" | "session_end");
        out.push_str(&format!("command = '''{}'''\n", post_bash(slug, with_body)));
        out.push_str(&format!("commandWindows = '{}'\n", post_powershell(slug, with_body)));
    }
    out.push_str(CODEX_END);
    out.push('\n');
    out
}

const CODEX_BEGIN: &str = "# >>> Tower hooks（Tower が自動で書き換える区間） >>>";
const CODEX_END: &str = "# <<< Tower hooks <<<";

/// プロファイルの hooks のテーブルだけを Tower の内容に差し替える。変える必要が無ければ None。
///
/// Codex はプロファイル使用中、フォルダの信頼などをこのファイルへ書き足す。書き足す位置は
/// ファイル末尾のコメントより前になるので、目印のコメントでは区切れない。そのためテーブルの見出しで分け、
/// `[[hooks.…]]` 以外のテーブルとトップレベルの設定はそのまま残す。
/// また、ファイルを書き換えると Codex が hook の信頼をやり直させるので、同じ内容なら書かない。
fn merge_codex_profile(existing: Option<&str>, block: &str) -> Option<String> {
    let Some(existing) = existing else { return Some(block.to_string()) };
    let (mut root, mut others) = (String::new(), String::new());
    // None: 最初の見出しより前、Some(true): hooks のテーブル、Some(false): それ以外のテーブル
    let mut section: Option<bool> = None;
    for line in existing.lines() {
        let t = line.trim_start();
        if t == CODEX_BEGIN || t == CODEX_END {
            continue;
        }
        if t.starts_with('[') {
            // Tower が書くのは配列のテーブルだけ。`[hooks.state…]` は Codex が hook の承認を書くところで、
            // 消すと起動のたびに承認をやり直させ、承認が済むまで SessionStart が届かない
            section = Some(t.starts_with("[[hooks."));
        }
        match section {
            None if !t.is_empty() && !t.starts_with('#') => {
                root.push_str(line);
                root.push('\n');
            }
            Some(false) => {
                others.push_str(line);
                others.push('\n');
            }
            _ => {}
        }
    }
    let merged = format!("{root}{block}{others}");
    (merged != existing).then_some(merged)
}

/// Copilot CLI 用。ユーザー単位の hooks フォルダに単独のファイルとして置く。
pub fn copilot_hooks() -> Value {
    const EVENTS: &[(&str, &str)] = &[
        ("sessionStart", "session_start"),
        ("userPromptSubmitted", "user_prompt_submit"),
        ("preToolUse", "pre_tool_use"),
        ("notification", "notification"),
        ("agentStop", "stop"),
        ("sessionEnd", "session_end"),
    ];
    let mut hooks = serde_json::Map::new();
    for (name, slug) in EVENTS {
        let with_body = matches!(*slug, "notification" | "session_start");
        hooks.insert(
            (*name).to_string(),
            json!([{
                "type": "command",
                "bash": post_bash(slug, with_body),
                "powershell": post_powershell(slug, with_body),
                "timeoutSec": 10
            }]),
        );
    }
    json!({ "version": 1, "hooks": hooks })
}

/// Antigravity CLI 用のプラグイン（`~/.gemini/config/plugins/tower/`）の hooks.json。
/// hook は `cmd /c` で実行され、コマンドの中の引用符は `\"` に変えて渡されるので（1.5.1 で確認）、
/// 引用符の要る curl は同じフォルダの tower-hook.cmd に書き、ここからは相対パスで呼ぶ（hook はプラグインのフォルダで動く）。
/// PreToolUse は、決定（decision）を返さないとツールが拒否されるので使わない。
/// 入力待ちを知らせる hook は無いので、入力待ちは画面から推測する（Agent::infers_status）
pub fn antigravity_hooks() -> Value {
    let run = |slug: &str| json!([{ "type": "command", "command": format!(".\\{AGY_SCRIPT} {slug}"), "timeout": 10 }]);
    json!({
        "tower": {
            "SessionStart": run("session_start body"),
            "PreInvocation": run("user_prompt_submit"),
            "PostToolUse": [{ "matcher": "*", "hooks": run("pre_tool_use") }],
            "Stop": run("stop")
        }
    })
}

const AGY_SCRIPT: &str = "tower-hook.cmd";

/// hook の本体。Tower の外で起動した agy では何もしない。hook は標準出力に JSON を返す決まりなので、最後に {} を出す。
/// 中身を送るのは SessionStart だけ（会話の記録ファイルの場所。最初の指示も含まれるが、Tower は使わない）
fn antigravity_script() -> String {
    let post = |body: &str| {
        format!(
            "curl.exe -s --max-time 1 -X POST -H \"Authorization: Bearer %DASH_HOOK_TOKEN%\" {body}\"http://127.0.0.1:%DASH_HOOK_PORT%/hook/%DASH_SESSION_ID%/%1\" >nul 2>&1"
        )
    };
    [
        "@echo off".to_string(),
        "if not defined DASH_HOOK_TOKEN goto done".to_string(),
        format!("if \"%2\"==\"body\" ({}) else ({})", post("--data-binary @- "), post("")),
        ":done".to_string(),
        "echo {}".to_string(),
    ]
    .join("\r\n")
        + "\r\n"
}

/// 利用者の設定（~/.claude/settings.json）の `tui` が "fullscreen" か。
/// Claude Code はフルスクリーンの起動に失敗したと数えると（~/.claude.json の fullscreenAutoDisabled）`tui` を無視して
/// 入力欄が下に固定されない描画に戻すが、環境変数 CLAUDE_CODE_NO_FLICKER は効いたままになる
/// （https://code.claude.com/docs/en/fullscreen.md）。設定どおりに描かせるため、起動時にこの変数を付けるのに使う
pub fn claude_wants_fullscreen() -> bool {
    let Some(b) = home_dir("CLAUDE_CONFIG_DIR", ".claude").and_then(|d| std::fs::read(d.join("settings.json")).ok()) else { return false };
    let v: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
    v.get("tui").and_then(Value::as_str) == Some("fullscreen")
}

pub(crate) fn home_dir(env: &str, default: &str) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(env) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join(default))
}

fn write(path: &Path, content: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // 内容が同じなら書かない（Codex は hook の内容のハッシュで信頼を管理している）
    if std::fs::read(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    std::fs::write(path, content)
}

/// Codex・Copilot CLI・Antigravity CLI の hooks ファイルを書き出す。
/// エージェントの設定フォルダがあるとき（＝使っているとき）だけ書き、利用者の既存ファイルには触れない。
pub fn write_agent_hooks() -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(codex) = home_dir("CODEX_HOME", ".codex").filter(|d| d.is_dir()) {
        let path = codex.join("tower.config.toml");
        let existing = std::fs::read_to_string(&path).ok();
        if let Some(content) = merge_codex_profile(existing.as_deref(), &codex_profile()) {
            if let Err(e) = write(&path, content.as_bytes()) {
                errors.push(format!("Codex の hooks を書き込めませんでした: {e}"));
            }
        }
    }
    // ~/.gemini は Gemini CLI も使うので、Antigravity CLI のフォルダがあるときだけ書く
    let gemini = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|h| PathBuf::from(h).join(".gemini"));
    if let Some(gemini) = gemini.filter(|d| d.join("antigravity-cli").is_dir()) {
        let dir = gemini.join("config").join("plugins").join("tower");
        let files: [(&str, Vec<u8>); 3] = [
            ("plugin.json", serde_json::to_vec_pretty(&json!({ "name": "tower" })).unwrap_or_default()),
            ("hooks.json", serde_json::to_vec_pretty(&antigravity_hooks()).unwrap_or_default()),
            (AGY_SCRIPT, antigravity_script().into_bytes()),
        ];
        for (name, content) in files {
            if let Err(e) = write(&dir.join(name), &content) {
                errors.push(format!("Antigravity CLI の hooks を書き込めませんでした: {e}"));
                break;
            }
        }
    }
    if let Some(copilot) = home_dir("COPILOT_HOME", ".copilot").filter(|d| d.is_dir()) {
        let content = serde_json::to_vec_pretty(&copilot_hooks()).unwrap_or_default();
        if let Err(e) = write(&copilot.join("hooks").join("tower.json"), &content) {
            errors.push(format!("Copilot CLI の hooks を書き込めませんでした: {e}"));
        }
    }
    errors
}

/// 受信口を開く。サーバーは [`serve`] に渡して動かす。
pub fn bind() -> Result<(tiny_http::Server, Endpoint), String> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| format!("hooks の受信口を開けませんでした: {e}"))?;
    let port = server.server_addr().to_ip().map(|a| a.port()).ok_or("hooks の受信ポートを取得できませんでした")?;
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("トークンを生成できませんでした: {e}"))?;
    let token = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok((server, Endpoint { port, token }))
}

fn header<'a>(req: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

/// 長さが同じなら一致・不一致で比較時間が変わらない
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn authorized(req: &tiny_http::Request, endpoint: &Endpoint) -> bool {
    // ブラウザからのリクエストは Origin が付くので、トークンに関係なく拒否する
    if header(req, "Origin").is_some() {
        return false;
    }
    let expected = format!("Bearer {}", endpoint.token);
    header(req, "Authorization").is_some_and(|v| same(v, &expected))
}

#[derive(Debug, PartialEq)]
enum Notice {
    Waiting(Option<String>),
    Idle,
    Other,
}

fn read_notification(body: &str) -> Notice {
    let Ok(v) = serde_json::from_str::<Value>(body.trim_start_matches('\u{feff}')) else { return Notice::Waiting(None) };
    match v.get("notification_type").and_then(|t| t.as_str()) {
        Some(IDLE_TYPE) => Notice::Idle,
        Some(t) if !WAITING_TYPES.contains(&t) => Notice::Other,
        _ => Notice::Waiting(v.get("message").and_then(|m| m.as_str()).map(String::from)),
    }
}

static TRANSCRIPT_LOG: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 会話の記録ファイルの切り替わりを書き残す場所（アプリのデータのフォルダ）
pub fn init_log(app_dir: &Path) {
    let _ = TRANSCRIPT_LOG.set(app_dir.join("transcript-switch.log"));
}

/// SessionStart・SessionEnd で届いた記録ファイルを、そのときの状態と一緒に transcript-switch.log に書き足す。
/// 作業中に会話の表示が空になることがあり、どの source の SessionStart で別のファイルへ切り替わったかを調べるため。
/// 書くのはファイルの場所と状態だけで、会話の中身は書かない
fn log_transcript_event(manager: &Manager, id: &str, event: &str, body: &str, path: Option<&Path>) {
    let Some(log) = TRANSCRIPT_LOG.get() else { return };
    let v: Value = serde_json::from_str(body.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let field = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
    let current = manager.transcript(id).ok().flatten();
    let status = manager.get(id).ok().map(|s| serde_json::to_string(&s.info().state.status).unwrap_or_default()).unwrap_or_default();
    let show = |p: Option<&Path>| p.map_or("-".to_string(), |p| p.display().to_string());
    let line = format!(
        "{} [{}] session={id} event={event} source={} agent_type={} status={status} changed={} exists={}\n  now: {}\n  new: {}\n",
        crate::session::now_ms(),
        env!("CARGO_PKG_VERSION"),
        field("source"),
        field("agent_type"),
        path.is_some() && current.as_deref() != path,
        path.is_some_and(Path::exists),
        show(current.as_deref()),
        show(path),
    );
    // 書き足し続けて大きくならないよう、1 MB を超えたら作り直す
    let large = std::fs::metadata(log).is_ok_and(|m| m.len() > 1 << 20);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(!large).write(true).truncate(large).open(log) {
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
    }
}

pub fn serve<R: Runtime>(server: tiny_http::Server, endpoint: Endpoint, app: AppHandle<R>, manager: Arc<Manager>) {
    std::thread::spawn(move || {
        for mut req in server.incoming_requests() {
            if !authorized(&req, &endpoint) {
                let _ = req.respond(tiny_http::Response::empty(403));
                continue;
            }
            let parts: Vec<String> =
                req.url().trim_matches('/').split('/').map(|s| s.to_string()).collect();
            // UTF-8 として正しくない部分があっても、本文全体は捨てない（read_to_string は空のまま失敗する）
            let mut raw = Vec::new();
            let _ = req.as_reader().take(1 << 20).read_to_end(&mut raw);
            let body = String::from_utf8_lossy(&raw);
            if parts.len() == 3 && parts[0] == "hook" {
                if parts[2] == STATUS_LINE {
                    if crate::usage::save_claude(&body) {
                        let _ = tauri::Emitter::emit(&app, "usage-changed", ());
                    }
                } else if parts[2] == "notification" {
                    match read_notification(&body) {
                        Notice::Waiting(message) => manager.apply_hook(&app, &parts[1], "notification", message),
                        Notice::Idle => manager.apply_hook(&app, &parts[1], "idle_prompt", None),
                        Notice::Other => {}
                    }
                } else {
                    if parts[2] == "session_start" {
                        let path = crate::transcript::path_from_hook(&body);
                        log_transcript_event(&manager, &parts[1], "session_start", &body, path.as_deref());
                        if let Some(path) = path {
                            manager.set_transcript(&parts[1], path);
                        }
                    }
                    // 今見ている会話とは別の会話の終わり（書き直して分かれる前の会話）なら、エージェントはまだ動いている
                    if parts[2] == "session_end" {
                        let ended = crate::transcript::path_from_hook(&body);
                        log_transcript_event(&manager, &parts[1], "session_end", &body, ended.as_deref());
                        let current = manager.transcript(&parts[1]).ok().flatten();
                        if ended.is_some() && current.is_some() && ended != current {
                            let _ = req.respond(tiny_http::Response::empty(204));
                            continue;
                        }
                    }
                    manager.apply_hook(&app, &parts[1], &parts[2], None);
                }
            }
            let _ = req.respond(tiny_http::Response::empty(204));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_types() {
        assert_eq!(read_notification(r#"{"message":"m"}"#), Notice::Waiting(Some("m".into())));
        assert_eq!(read_notification(r#"{"notification_type":"permission_prompt"}"#), Notice::Waiting(None));
        assert_eq!(read_notification(r#"{"notification_type":"idle_prompt","message":"m"}"#), Notice::Idle);
        assert_eq!(read_notification(r#"{"notification_type":"shell_completed"}"#), Notice::Other);
        assert_eq!(read_notification(r#"{"notification_type":"agent_idle"}"#), Notice::Other);
        // Codex の PermissionRequest は中身を送らない
        assert_eq!(read_notification(""), Notice::Waiting(None));
        // BOM 付きでも読める
        assert_eq!(read_notification("\u{feff}{\"notification_type\":\"agent_idle\"}"), Notice::Other);
    }

    #[test]
    fn status_line_keeps_the_users_command() {
        let user = json!({"type": "command", "command": "echo mine", "padding": 1});
        let line = status_line(Some(user));
        let cmd = line["command"].as_str().unwrap();
        assert!(cmd.starts_with("input=$(cat); case \"$input\" in *'\"rate_limits\"'*)"));
        assert!(cmd.ends_with("; printf '%s' \"$input\" | { echo mine\n}"));
        assert_eq!(line["padding"], json!(1));
        // 利用者のステータスラインが無ければ、送るだけで何も出さない
        let none = status_line(None);
        assert!(none["command"].as_str().unwrap().ends_with("esac"));
    }

    #[test]
    fn codex_profile_keeps_codex_additions() {
        let block = codex_profile();
        // フォルダの信頼と、hook の承認（Codex 0.172 で確認した形）
        let trust = "[projects.'c:\\repo']\ntrust_level = \"trusted\"\n\n[hooks.state]\n\n[hooks.state.'C:\\Users\\me\\.codex\\tower.config.toml:stop:0:0']\ntrusted_hash = \"sha256:00\"\n";
        // 新規作成
        assert_eq!(merge_codex_profile(None, &block).unwrap(), block);

        // Codex は末尾のコメント（終わりの目印）より前にテーブルを書き足す
        let end = format!("{CODEX_END}\n");
        let by_codex = format!("model = \"x\"\n{}{trust}{end}", block.replace(&end, ""));
        let merged = merge_codex_profile(Some(&by_codex), &block).unwrap();
        // フォルダの信頼・hook の承認・トップレベルの設定は残る
        assert_eq!(merged, format!("model = \"x\"\n{block}{trust}"));
        // 一度整えた後は、同じ内容なら書き換えない
        assert_eq!(merge_codex_profile(Some(&merged), &block), None);

        // hooks の中身が変わったときは hooks だけ差し替える
        let old = merged.replace("timeout = 10", "timeout = 9");
        assert_eq!(merge_codex_profile(Some(&old), &block).unwrap(), merged);
    }

    #[test]
    fn antigravity_hooks_shape() {
        let h = antigravity_hooks();
        let commands: Vec<String> = ["SessionStart", "PreInvocation", "Stop"]
            .iter()
            .map(|e| h["tower"][e][0]["command"].as_str().unwrap().to_string())
            .chain([h["tower"]["PostToolUse"][0]["hooks"][0]["command"].as_str().unwrap().to_string()])
            .collect();
        assert_eq!(commands, [".\\tower-hook.cmd session_start body", ".\\tower-hook.cmd user_prompt_submit", ".\\tower-hook.cmd stop", ".\\tower-hook.cmd pre_tool_use"]);
        // 引用符を入れると壊れる（cmd /c に \" で渡される）
        assert!(commands.iter().all(|c| !c.contains('"')));
        assert_eq!(h["tower"]["PostToolUse"][0]["matcher"], "*");
        // 決定を返さないとツールが拒否されるので、PreToolUse は置かない
        assert!(h["tower"].get("PreToolUse").is_none());

        let s = antigravity_script();
        assert!(s.contains("\r\n") && !s.replace("\r\n", "").contains('\n'), "cmd のファイルは CRLF");
        assert!(s.contains("if not defined DASH_HOOK_TOKEN goto done"));
        assert!(s.trim_end().ends_with("echo {}"));
    }

    #[test]
    fn codex_profile_is_valid_toml_shape() {
        let p = codex_profile();
        // PowerShell 版は一重引用符のリテラル文字列に入れるので、一重引用符を含んではいけない
        for line in p.lines().filter(|l| l.starts_with("commandWindows")) {
            assert_eq!(line.matches('\'').count(), 2, "{line}");
        }
        assert!(p.contains("[[hooks.PermissionRequest]]"));
    }
}
