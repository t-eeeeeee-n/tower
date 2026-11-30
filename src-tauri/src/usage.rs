//! エージェントごとの使用制限（5 時間の枠と 1 週間の枠の使用率と、リセットの時刻）。
//!
//! Claude Code はステータスラインのコマンドに渡す JSON の `rate_limits` に載せる
//! （https://code.claude.com/docs/en/statusline.md 。Pro・Max などの契約で、最初の応答のあとにだけ入る）。
//! Tower のセッションのステータスラインから受信口に送らせ、最後に見た値をファイルに残す。
//! Codex は app-server の `account/rateLimits/read` で今の値を聞く。聞けないとき（Codex が npm で入っていないなど）は、
//! 会話の記録（`sessions/…/rollout-*.jsonl`）の token_count に書かれた `rate_limits` を新しい記録から読む。
//! 記録だけに頼れないのは、`codex exec --ephemeral` のように記録を残さない使い方では、使っても値が増えないため。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Window {
    /// 0〜100
    pub used: f64,
    /// Unix 時間（秒）
    pub resets_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub five_hour: Option<Window>,
    pub week: Option<Window>,
}

#[derive(Serialize)]
pub struct Usage {
    pub claude: Option<Limits>,
    pub codex: Option<Limits>,
}

static CLAUDE_FILE: OnceLock<PathBuf> = OnceLock::new();
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();

pub fn init(app_dir: &Path, app: tauri::AppHandle) {
    let _ = CLAUDE_FILE.set(app_dir.join("usage-claude.json"));
    let _ = APP.set(app);
}

pub fn read() -> Usage {
    let claude = CLAUDE_FILE.get().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(&b).ok());
    let codex = codex_live().or_else(|| crate::hooks::home_dir("CODEX_HOME", ".codex").and_then(|h| codex_limits(&h.join("sessions"))));
    Usage { claude, codex }
}

const CODEX_ASK_EVERY: Duration = Duration::from_secs(180);
const CODEX_ASK_TIMEOUT: Duration = Duration::from_secs(20);

struct Live {
    limits: Option<Limits>,
    asked: Option<Instant>,
    asking: bool,
}

static CODEX_LIVE: Mutex<Live> = Mutex::new(Live { limits: None, asked: None, asking: false });

/// 最後に app-server から聞いた値を返し、間が空いていれば裏で聞き直す。値が変わったら usage-changed を送る
fn codex_live() -> Option<Limits> {
    let mut live = CODEX_LIVE.lock().unwrap_or_else(|e| e.into_inner());
    let due = live.asked.is_none_or(|t| t.elapsed() >= CODEX_ASK_EVERY);
    if due && !live.asking {
        live.asked = Some(Instant::now());
        if let Some(exe) = codex_exe() {
            live.asking = true;
            std::thread::spawn(move || {
                let got = ask_codex(&exe);
                let mut live = CODEX_LIVE.lock().unwrap_or_else(|e| e.into_inner());
                live.asking = false;
                if got.is_some() && got != live.limits {
                    live.limits = got;
                    drop(live);
                    if let Some(app) = APP.get() {
                        let _ = tauri::Emitter::emit(app, "usage-changed", ());
                    }
                }
            });
        }
    }
    live.limits.clone()
}

/// npm の `codex` は .cmd から node を経て本体を起動する。.cmd を止めても本体が残るので、本体を直接起動する
fn codex_exe() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(Path::new(&appdata).join("npm"));
    }
    let native = if cfg!(windows) { "codex.exe" } else { "codex" };
    let (package, triple) = if cfg!(target_arch = "aarch64") { ("codex-win32-arm64", "aarch64-pc-windows-msvc") } else { ("codex-win32-x64", "x86_64-pc-windows-msvc") };
    dirs.iter().find_map(|d| {
        let direct = d.join(native);
        if direct.is_file() {
            return Some(direct);
        }
        let bundled = d.join("node_modules/@openai/codex/node_modules/@openai").join(package).join("vendor").join(triple).join("bin").join(native);
        bundled.is_file().then_some(bundled)
    })
}

/// app-server は標準入力が閉じると終わる。返事が来ないときは CODEX_ASK_TIMEOUT で止める
fn ask_codex(exe: &Path) -> Option<Limits> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(exe);
    cmd.arg("app-server").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: GUI アプリから呼ぶとコンソールウィンドウが一瞬開くのを防ぐ
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let requests = [
        r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tower","version":"0"}}}"#,
        r#"{"method":"initialized"}"#,
        r#"{"id":2,"method":"account/rateLimits/read"}"#,
    ];
    if requests.iter().any(|r| writeln!(stdin, "{r}").is_err()) || stdin.flush().is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let found = BufReader::new(stdout).lines().map_while(Result::ok).find_map(|l| {
            let v: Value = serde_json::from_str(&l).ok()?;
            (v.get("id").and_then(Value::as_i64) == Some(2)).then_some(v)
        });
        let _ = tx.send(found);
    });
    let reply = rx.recv_timeout(CODEX_ASK_TIMEOUT).ok().flatten();
    drop(stdin);
    if reply.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    app_server_limits(&reply?)
}

fn app_server_limits(reply: &Value) -> Option<Limits> {
    let rl = reply.pointer("/result/rateLimits").filter(|r| r.is_object())?;
    let mut limits = Limits::default();
    for key in ["primary", "secondary"] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let used = w.get("usedPercent").and_then(Value::as_f64);
        let resets_at = w.get("resetsAt").and_then(epoch);
        let (Some(used), Some(resets_at)) = (used, resets_at) else { continue };
        put_window(&mut limits, w.get("windowDurationMins").and_then(Value::as_u64), Window { used, resets_at });
    }
    (limits.five_hour.is_some() || limits.week.is_some()).then_some(limits)
}

/// 枠の長さ（分）で見分ける。5 時間（300 分）と 1 週間（10080 分）
fn put_window(limits: &mut Limits, minutes: Option<u64>, window: Window) {
    match minutes {
        Some(m) if m <= 24 * 60 => limits.five_hour = Some(window),
        Some(_) => limits.week = Some(window),
        None => {}
    }
}

/// ステータスラインの入力から使用率を取り出して残す。入力のほかの項目（作業フォルダやモデルなど）は捨てる。
/// 変わったら true
pub fn save_claude(body: &str) -> bool {
    let Some(limits) = claude_limits(body) else { return false };
    let Some(file) = CLAUDE_FILE.get() else { return false };
    let old: Option<Limits> = std::fs::read(file).ok().and_then(|b| serde_json::from_slice(&b).ok());
    if old.as_ref() == Some(&limits) {
        return false;
    }
    std::fs::write(file, serde_json::to_vec(&limits).unwrap_or_default()).is_ok()
}

fn claude_limits(body: &str) -> Option<Limits> {
    let v: Value = serde_json::from_str(body.trim_start_matches('\u{feff}')).ok()?;
    let rl = v.get("rate_limits")?;
    let window = |k: &str| {
        let w = rl.get(k)?;
        Some(Window { used: w.get("used_percentage")?.as_f64()?, resets_at: epoch(w.get("resets_at")?)? })
    };
    let limits = Limits { five_hour: window("five_hour"), week: window("seven_day") };
    (limits.five_hour.is_some() || limits.week.is_some()).then_some(limits)
}

fn epoch(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

/// 新しい記録ほど新しい値なので、新しい日・新しいファイルから順に、使用率が書かれた最後の行を探す
const CODEX_FILES: usize = 12;
const CODEX_TAIL: u64 = 512 * 1024;

fn codex_limits(root: &Path) -> Option<Limits> {
    let mut files: Vec<PathBuf> = crate::transcript::day_dirs(root).iter().take(2).flat_map(|d| crate::transcript::rollouts_in(d)).collect();
    // 名前は「rollout-日時-id」なので、圧縮したものと混ぜても名前の順が新しさの順になる
    files.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));
    files.iter().rev().take(CODEX_FILES).find_map(|f| codex_file_limits(f))
}

const CODEX_ZST_MAX: u64 = 64 * 1024 * 1024;

fn codex_file_limits(path: &Path) -> Option<Limits> {
    if path.extension().is_some_and(|e| e == "zst") {
        let text = crate::transcript::read_rollout(path, CODEX_ZST_MAX)?;
        return text.lines().rev().filter(|l| l.contains("\"rate_limits\"")).find_map(codex_line_limits);
    }
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(CODEX_TAIL))).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines().rev().filter(|l| l.contains("\"rate_limits\"")).find_map(codex_line_limits)
}

fn codex_line_limits(line: &str) -> Option<Limits> {
    let v: Value = serde_json::from_str(line).ok()?;
    let rl = v.pointer("/payload/rate_limits").filter(|r| r.is_object())?;
    let mut limits = Limits::default();
    for key in ["primary", "secondary"] {
        let Some(w) = rl.get(key).filter(|w| w.is_object()) else { continue };
        let window = Window { used: w.get("used_percent")?.as_f64()?, resets_at: epoch(w.get("resets_at")?)? };
        put_window(&mut limits, w.get("window_minutes").and_then(Value::as_u64), window);
    }
    (limits.five_hour.is_some() || limits.week.is_some()).then_some(limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_rate_limits() {
        let body = r#"{"model":{"display_name":"Opus"},"rate_limits":{"five_hour":{"used_percentage":38.5,"resets_at":1793862571},"seven_day":{"used_percentage":12,"resets_at":1794449371}}}"#;
        let l = claude_limits(body).unwrap();
        assert_eq!(l.five_hour, Some(Window { used: 38.5, resets_at: 1793862571 }));
        assert_eq!(l.week, Some(Window { used: 12.0, resets_at: 1794449371 }));
        // 片方の枠だけのこともある
        let only = claude_limits(r#"{"rate_limits":{"seven_day":{"used_percentage":3,"resets_at":1}}}"#).unwrap();
        assert!(only.five_hour.is_none() && only.week.is_some());
        assert!(claude_limits(r#"{"model":{}}"#).is_none());
    }

    #[test]
    fn codex_rate_limits_from_app_server() {
        let reply: Value = serde_json::from_str(r#"{"id":2,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":58,"windowDurationMins":300,"resetsAt":1796032801},"secondary":{"usedPercent":9,"windowDurationMins":10080,"resetsAt":1796619601},"planType":"team"}}}"#).unwrap();
        let l = app_server_limits(&reply).unwrap();
        assert_eq!(l.five_hour, Some(Window { used: 58.0, resets_at: 1796032801 }));
        assert_eq!(l.week, Some(Window { used: 9.0, resets_at: 1796619601 }));
        // ChatGPT でログインしていないと枠が無い
        assert!(app_server_limits(&serde_json::from_str(r#"{"id":2,"result":{"rateLimits":{"primary":null,"secondary":null}}}"#).unwrap()).is_none());
        assert!(app_server_limits(&serde_json::from_str(r#"{"id":2,"error":{"message":"not logged in"}}"#).unwrap()).is_none());
    }

    #[test]
    fn codex_rate_limits_from_the_newest_rollout() {
        let root = std::env::temp_dir().join(format!("tower-usage-{}", std::process::id())).join("sessions");
        let day = root.join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let line = |used: f64| {
            format!(
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":{used},"window_minutes":300,"resets_at":100}},"secondary":{{"used_percent":1.0,"window_minutes":10080,"resets_at":200}}}}}}}}"#
            )
        };
        std::fs::write(day.join("rollout-2026-11-05T10-00-00-a.jsonl"), format!("{}\n{}\n", line(5.0), line(7.0))).unwrap();
        // 新しい記録に、まだ使用率が無い
        std::fs::write(day.join("rollout-2026-11-05T11-00-00-b.jsonl"), "{\"type\":\"session_meta\",\"payload\":{}}\n").unwrap();
        let l = codex_limits(&root).unwrap();
        assert_eq!(l.five_hour, Some(Window { used: 7.0, resets_at: 100 }));
        assert_eq!(l.week, Some(Window { used: 1.0, resets_at: 200 }));

        // 閉じた記録は圧縮されている
        let packed = ruzstd::encoding::compress_to_vec(format!("{}
", line(9.0)).as_bytes(), ruzstd::encoding::CompressionLevel::Fastest);
        std::fs::write(day.join("rollout-2026-11-05T12-00-00-c.jsonl.zst"), packed).unwrap();
        assert_eq!(codex_limits(&root).unwrap().five_hour, Some(Window { used: 9.0, resets_at: 100 }));
        std::fs::remove_dir_all(root.parent().unwrap()).ok();
    }
}
