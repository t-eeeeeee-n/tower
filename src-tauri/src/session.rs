use std::collections::HashMap;
use std::io::{Read, Write};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Runtime};

use crate::agent::{infer_status, Agent};
use crate::hooks::Endpoint;
use crate::job::Job;

#[derive(Clone, Copy, Serialize, PartialEq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// bashだけが動いている（エージェント未起動、または終了後）
    Shell,
    /// エージェント起動中
    Starting,
    /// 応答完了・次の指示待ち
    Idle,
    /// 作業中
    Running,
    /// 承認や入力を待っている
    Waiting,
    /// プロセス終了
    Exited,
}

#[derive(Clone, Serialize)]
pub struct StatusInfo {
    pub status: Status,
    pub since: u64,
    pub message: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct SessionInfo {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub created: u64,
    /// 起動したエージェント（前回のセッションを再開するときに使う）
    pub agent: Agent,
    #[serde(flatten)]
    pub state: StatusInfo,
}

#[derive(Clone, Serialize)]
struct StatusEvent {
    id: String,
    #[serde(flatten)]
    state: StatusInfo,
}

#[derive(Serialize)]
pub struct Peek {
    pub id: String,
    /// 呼び出し側が知っている seq から画面が変わっていなければ None（毎秒送り直さないため）
    pub lines: Option<Vec<Vec<Span>>>,
    /// エージェントがカーソルを隠しているか（隠していても、日本語入力の変換中の文字を出す位置には使う）
    pub cursor_hidden: bool,
    /// 入力欄の下の行（`footer_lines`）。lines と同じく、画面が変わっていなければ None
    pub footer: Option<Vec<Vec<Span>>>,
    pub seq: u64,
}

/// 画面の 1 行のうち、同じ色と飾りが続く文字のまとまり。
/// 色は 0 が既定、1〜256 が 256 色の番号 + 1、`RGB_FLAG` 付きが 24 ビット色
#[derive(Serialize, Debug, PartialEq)]
pub struct Span {
    pub t: String,
    pub fg: u32,
    pub bg: u32,
    /// BOLD などの組み合わせ
    pub f: u8,
}

pub const RGB_FLAG: u32 = 1 << 24;
pub const BOLD: u8 = 1;
pub const DIM: u8 = 2;
pub const ITALIC: u8 = 4;
pub const UNDERLINE: u8 = 8;
pub const INVERSE: u8 = 16;
pub const CURSOR: u8 = 32;

/// 仮想端末に残すスクロール履歴の行数。設定で変えられ、変えた値は新しく作るセッションから使う
/// （vt100 の履歴の大きさは作るときに決まる）。フロントは xterm.js の scrollback をこれより大きくする
const SCROLLBACK_DEFAULT: usize = 2000;
const SCROLLBACK_RANGE: std::ops::RangeInclusive<usize> = 1000..=10000;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// 仮想端末の状態と、表示中なら出力の送り先
struct Term {
    parser: vt100::Parser,
    sink: Option<Channel<String>>,
    /// UTF-8の途中で切れたバイト（日本語が読み込みの境界で割れることがある）
    carry: Vec<u8>,
    /// 出力やサイズの変更のたびに増やす
    seq: u64,
    /// 最後にサイズを変えた時刻。エージェントはサイズが変わると画面を描き直すので、状態の推測ではその変化を作業とみなさない
    resized_at: u64,
}

const RESIZE_REDRAW_MS: u64 = 2000;

impl Term {
    fn decode(&mut self, bytes: &[u8]) -> String {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(bytes);
        let mut out = String::with_capacity(buf.len());
        let mut rest: &[u8] = &buf;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    break;
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    out.push_str(unsafe { std::str::from_utf8_unchecked(&rest[..valid]) });
                    match e.error_len() {
                        // 末尾が文字の途中 → 次の読み込みと結合する
                        None => {
                            self.carry = rest[valid..].to_vec();
                            break;
                        }
                        Some(len) => {
                            out.push('\u{FFFD}');
                            rest = &rest[valid + len..];
                        }
                    }
                }
            }
        }
        out
    }
}

pub struct Session {
    pub id: String,
    name: Mutex<String>,
    pub cwd: String,
    pub created: u64,
    /// 途中で別のエージェントや bash に切り替えられる（`Manager::switch_agent`）
    agent: Arc<Mutex<Agent>>,
    pub root_pid: Option<u32>,
    state: Arc<Mutex<StatusInfo>>,
    term: Arc<Mutex<Term>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    /// hooks のイベントが一度でも届いたか。届くまでは画面から状態を推測する
    hooks_seen: Arc<AtomicBool>,
    /// 確認に答えてから、次の hooks のイベントが届くまでの間か。その間も画面から推測する
    answered: Arc<AtomicBool>,
    /// Claude Code の会話の記録（JSONL）。SessionStart の hook で届き、/clear や再開のたびに変わる
    transcript: Mutex<Option<PathBuf>>,
    job: Option<Job>,
}

impl Session {
    pub fn info(&self) -> SessionInfo {
        SessionInfo {
            id: self.id.clone(),
            name: self.name.lock().unwrap().clone(),
            cwd: self.cwd.clone(),
            created: self.created,
            agent: self.agent(),
            state: self.state.lock().unwrap().clone(),
        }
    }

    pub fn agent(&self) -> Agent {
        *self.agent.lock().unwrap()
    }
}

pub struct ShellSpec {
    pub program: String,
    pub args: Vec<String>,
}

/// Git Bash の bash.exe を探す（git-bash.exe はminttyが起動するので使わない）
pub fn find_shell() -> ShellSpec {
    if cfg!(windows) {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for var in ["TOWER_BASH", "CLAUDE_CODE_GIT_BASH_PATH"] {
            if let Ok(p) = std::env::var(var) {
                candidates.push(PathBuf::from(p));
            }
        }
        for var in ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"] {
            if let Ok(base) = std::env::var(var) {
                let base = PathBuf::from(base);
                candidates.push(base.join("Git").join("bin").join("bash.exe"));
                candidates.push(base.join("Programs").join("Git").join("bin").join("bash.exe"));
            }
        }
        for c in candidates {
            if c.is_file() {
                return ShellSpec {
                    program: c.to_string_lossy().into_owned(),
                    args: vec!["--login".into(), "-i".into()],
                };
            }
        }
        // 見つからなければPATH上のbashに賭ける
        ShellSpec { program: "bash.exe".into(), args: vec!["--login".into(), "-i".into()] }
    } else {
        ShellSpec { program: "bash".into(), args: vec!["-i".into()] }
    }
}

pub struct Manager {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    active: Mutex<Option<String>>,
    next_id: AtomicU64,
    pub hooks_settings: PathBuf,
    /// hooks の受信口。開けなかったときは None（状態表示が無効になるだけで、セッションは動く）
    pub hook: Option<Endpoint>,
    pub shell: ShellSpec,
    scrollback: AtomicUsize,
}

impl Manager {
    pub fn new(hooks_settings: PathBuf, hook: Option<Endpoint>) -> Self {
        Manager {
            sessions: Mutex::new(HashMap::new()),
            active: Mutex::new(None),
            next_id: AtomicU64::new(1),
            hooks_settings,
            hook,
            shell: find_shell(),
            scrollback: AtomicUsize::new(SCROLLBACK_DEFAULT),
        }
    }

    pub fn set_scrollback(&self, lines: usize) {
        let lines = lines.clamp(*SCROLLBACK_RANGE.start(), *SCROLLBACK_RANGE.end());
        self.scrollback.store(lines, Ordering::Relaxed);
    }

    pub fn get(&self, id: &str) -> Result<Arc<Session>, String> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| format!("セッション {id} が見つかりません"))
    }

    pub fn all(&self) -> Vec<Arc<Session>> {
        let mut v: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|s| s.created);
        v
    }

    pub fn has_live(&self) -> bool {
        self.sessions.lock().unwrap().values().any(|s| s.state.lock().unwrap().status != Status::Exited)
    }

    pub fn create<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        name: String,
        cwd: String,
        agent: Agent,
        resume: bool,
        resume_id: Option<&str>,
        extra_args: &str,
    ) -> Result<SessionInfo, String> {
        if resume_id.is_some_and(|id| !crate::history::valid_id(id)) {
            return Err("会話の ID として使えません".into());
        }
        if !Path::new(&cwd).is_dir() {
            return Err(format!("フォルダが見つかりません: {cwd}"));
        }
        let id = format!("s{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let (rows, cols) = (30u16, 120u16);

        let pair = native_pty_system()
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| format!("PTYを開けませんでした: {e}"))?;

        let mut cmd = CommandBuilder::new(&self.shell.program);
        cmd.args(&self.shell.args);
        cmd.cwd(&cwd);
        cmd.env("DASH_SESSION_ID", &id);
        if let Some(hook) = &self.hook {
            cmd.env("DASH_HOOK_PORT", hook.port.to_string());
            cmd.env("DASH_HOOK_TOKEN", &hook.token);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // 後から Claude Code に切り替えることもあるので、最初のエージェントに関わらず渡す（読むのは Claude Code だけ）
        if crate::hooks::claude_wants_fullscreen() {
            cmd.env("CLAUDE_CODE_NO_FLICKER", "1");
        }
        // Git Bash の --login がホームに cd しないようにする
        cmd.env("CHERE_INVOKING", "1");
        // Tower 自体が Claude Code の中から起動されると、親セッションの目印が引き継がれ、
        // 中の Claude Code が子セッション扱いになって会話を保存しない（--continue で再開できない）
        for var in [
            "CLAUDECODE",
            "CLAUDE_PID",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_SESSION_ATTENDED",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
        ] {
            cmd.env_remove(var);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("{} を起動できませんでした: {e}", self.shell.program))?;
        drop(pair.slave);

        let root_pid = child.process_id();
        let job = match root_pid.map(Job::for_process) {
            Some(Ok(j)) => Some(j),
            Some(Err(e)) => {
                eprintln!("[tower] Job Object を作れませんでした: {e}");
                None
            }
            None => None,
        };

        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = Arc::new(Mutex::new(pair.master.take_writer().map_err(|e| e.to_string())?));
        let killer = child.clone_killer();

        let initial = if agent == Agent::Shell { Status::Shell } else { Status::Starting };
        let state = Arc::new(Mutex::new(StatusInfo { status: initial, since: now_ms(), message: None }));
        let term = Arc::new(Mutex::new(Term {
            parser: vt100::Parser::new(NonZero::new(rows).unwrap(), NonZero::new(cols).unwrap(), self.scrollback.load(Ordering::Relaxed)),
            sink: None,
            carry: Vec::new(),
            seq: 0,
            resized_at: 0,
        }));

        // 出力の読み取り：常に仮想端末へ流し、表示中のときだけフロントへ送る
        {
            let term = term.clone();
            let writer = writer.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let n = match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    let mut t = term.lock().unwrap();
                    t.parser.process(&buf[..n]);
                    t.seq += 1;
                    let text = t.decode(&buf[..n]);
                    // ConPTY は起動時などにカーソル位置を問い合わせ、応答まで出力を止める。
                    // 表示中なら xterm.js が答えるので、誰も表示していないときだけ代わりに答える。
                    if t.sink.is_none() && contains(&buf[..n], b"\x1b[6n") {
                        let (row, col) = t.parser.screen().cursor_position();
                        let reply = format!("\x1b[{};{}R", row + 1, col + 1);
                        let mut w = writer.lock().unwrap();
                        let _ = w.write_all(reply.as_bytes());
                        let _ = w.flush();
                    }
                    if !text.is_empty() {
                        if let Some(sink) = &t.sink {
                            if sink.send(text).is_err() {
                                t.sink = None;
                            }
                        }
                    }
                }
            });
        }

        // 終了検知：ConPTYでは読み取りがEOFにならないことがあるため、プロセスの終了を待つ
        {
            let state = state.clone();
            let app = app.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                let _ = child.wait();
                let info = {
                    let mut s = state.lock().unwrap();
                    *s = StatusInfo { status: Status::Exited, since: now_ms(), message: None };
                    s.clone()
                };
                let _ = app.emit("session-status", StatusEvent { id, state: info });
            });
        }

        // hooks を使えないエージェントは、画面の変化と内容から状態を推測する。
        // hooks を使うエージェントも、最初のイベントが届くまでは推測する
        // （Codex は最初の指示を送るまで SessionStart を送らず、起動直後の確認画面にも hooks が無いため）
        let hooks_seen = Arc::new(AtomicBool::new(false));
        let answered = Arc::new(AtomicBool::new(false));
        let agent_now = Arc::new(Mutex::new(agent));
        {
            let agent_now = agent_now.clone();
            let hooks_seen = hooks_seen.clone();
            let answered = answered.clone();
            let term = term.clone();
            let state = state.clone();
            let app = app.clone();
            let id = id.clone();
            std::thread::spawn(move || {
                let mut last = String::new();
                let mut changed_at = now_ms();
                let guessing = || {
                    let agent = *agent_now.lock().unwrap();
                    agent != Agent::Shell
                        && (agent.infers_status() || !hooks_seen.load(Ordering::Relaxed) || answered.load(Ordering::Relaxed))
                };
                let mut was_guessing = true;
                loop {
                    std::thread::sleep(Duration::from_millis(700));
                    if state.lock().unwrap().status == Status::Exited {
                        break;
                    }
                    if !guessing() {
                        was_guessing = false;
                        continue;
                    }
                    if !was_guessing {
                        was_guessing = true;
                        changed_at = now_ms();
                    }
                    let (screen, resized_at) = {
                        let t = term.lock().unwrap();
                        (t.parser.screen().contents(), t.resized_at)
                    };
                    if screen != last {
                        last = screen;
                        if now_ms().saturating_sub(resized_at) >= RESIZE_REDRAW_MS {
                            changed_at = now_ms();
                        }
                    }
                    let next = infer_status(&last, now_ms().saturating_sub(changed_at));
                    if !guessing() {
                        continue;
                    }
                    set_status(&app, &id, &state, next, None);
                }
            });
        }

        let settings = self.hooks_settings.to_string_lossy().replace('\\', "/");
        let line = match resume_id {
            Some(id) => agent.resume_line(&settings, id, extra_args),
            None => agent.launch_line(&settings, resume, extra_args),
        };
        if let Some(line) = line {
            let mut w = writer.lock().unwrap();
            let _ = w.write_all(line.as_bytes());
            let _ = w.flush();
        }

        let session = Arc::new(Session {
            id: id.clone(),
            name: Mutex::new(name),
            cwd,
            created: now_ms(),
            agent: agent_now,
            root_pid,
            state,
            term,
            writer,
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
            hooks_seen,
            answered,
            transcript: Mutex::new(None),
            job,
        });
        let info = session.info();
        self.sessions.lock().unwrap().insert(id, session);
        Ok(info)
    }

    /// 表示するセッションを切り替え、スクロール履歴と現在の画面を返す。以降の出力は channel に流れる。
    pub fn attach(&self, id: &str, cols: u16, rows: u16, channel: Channel<String>) -> Result<String, String> {
        let session = self.get(id)?;
        {
            let mut active = self.active.lock().unwrap();
            if let Some(prev) = active.take() {
                if let Ok(prev) = self.get(&prev) {
                    prev.term.lock().unwrap().sink = None;
                }
            }
            *active = Some(id.to_string());
        }
        // 同じロックの中でサイズ合わせ・画面取得・送り先設定を行うので、出力の取りこぼしや重複が起きない
        let mut t = session.term.lock().unwrap();
        resize_locked(&session, &mut t, cols, rows);
        let mut snapshot = history(&mut t.parser);
        if !snapshot.is_empty() {
            // 履歴の最後の行まで画面の外（xterm.js のスクロール履歴）へ押し出してから、今の画面を描く
            let rows = t.parser.screen().size().0.get();
            snapshot.push_str(&"\r\n".repeat(usize::from(rows) - 1));
        }
        snapshot.push_str(&t.parser.screen().state_formatted());
        t.sink = Some(channel);
        Ok(snapshot)
    }

    /// 全セッションの出力の末尾（スクロール履歴を含め、最後の空行を除いた max_lines 行）を返す。
    /// known に渡された seq から変わっていないセッションは、行を返さない
    pub fn peek(&self, max_lines: usize, known: &HashMap<String, u64>) -> Vec<Peek> {
        self.all()
            .iter()
            .map(|s| {
                let mut t = s.term.lock().unwrap();
                let seq = t.seq;
                let changed = known.get(&s.id) != Some(&seq);
                let lines = changed.then(|| tail_lines(&mut t.parser, max_lines));
                let footer = changed.then(|| footer_lines(t.parser.screen()));
                Peek { id: s.id.clone(), lines, cursor_hidden: t.parser.screen().hide_cursor(), footer, seq }
            })
            .collect()
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("名前を入力してください".into());
        }
        *self.get(id)?.name.lock().unwrap() = name.to_string();
        Ok(())
    }

    pub fn write(&self, id: &str, data: &str) -> Result<(), String> {
        let session = self.get(id)?;
        {
            let mut w = session.writer.lock().unwrap();
            w.write_all(data.as_bytes()).map_err(|e| e.to_string())?;
            w.flush().map_err(|e| e.to_string())?;
        }
        // 確認に答えても、次の hooks のイベント（次のツールの PreToolUse か Stop）は、許可したコマンドが終わるまで届かないことがある。
        // 次のイベントまでは画面から推測する。すぐ作業中にはしない（複数の質問では、答えても次の質問が出るだけのため）
        // Esc で取り消したときも、Stop は届かない。作業中に Esc で止めたときも同じなので、画面から推測して指示待ちに戻す
        let confirms = data.contains('\r') || data == "\x1b" || (data.len() == 1 && data.as_bytes()[0].is_ascii_digit());
        let status = session.state.lock().unwrap().status;
        let stops = data == "\x1b" && status == Status::Running;
        if ((confirms && status == Status::Waiting) || stops)
            && !session.agent().infers_status()
            && session.hooks_seen.load(Ordering::Relaxed)
        {
            session.answered.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// 動いているエージェントを終わらせ、同じ bash で別のエージェントを起動する（`Agent::Shell` なら bash のまま）。
    /// エージェントの終わらせ方（/exit など）はエージェントごとに違い、作業中は受け付けないこともあるので、
    /// bash 以外のプロセスをまとめて終了させる。bash で動かしていたコマンドも終了する
    pub fn switch_agent<R: Runtime>(&self, app: &AppHandle<R>, id: &str, agent: Agent, extra_args: &str) -> Result<SessionInfo, String> {
        let session = self.get(id)?;
        if session.state.lock().unwrap().status == Status::Exited {
            return Err("終了したセッションは切り替えられません".into());
        }
        match (session.root_pid, &session.job) {
            (Some(root), Some(job)) => kill_descendants(root, job)?,
            _ => return Err("このセッションでは切り替えられません（プロセスを管理できていません）".into()),
        }
        // 終わらせたエージェントが代替画面やマウスの報告を切り替えたまま残すので、bash の画面に戻す
        {
            let mut t = session.term.lock().unwrap();
            t.parser.process(TERM_RESET.as_bytes());
            t.seq += 1;
            if let Some(sink) = &t.sink {
                if sink.send(TERM_RESET.to_string()).is_err() {
                    t.sink = None;
                }
            }
        }
        *session.agent.lock().unwrap() = agent;
        session.hooks_seen.store(false, Ordering::Relaxed);
        session.answered.store(false, Ordering::Relaxed);
        *session.transcript.lock().unwrap() = None;
        let next = if agent == Agent::Shell { Status::Shell } else { Status::Starting };
        set_status(app, id, &session.state, next, None);
        let settings = self.hooks_settings.to_string_lossy().replace('\\', "/");
        // 終わらせたエージェントの表示が画面の途中に残り、bash のプロンプトがその間に出る。
        // ConPTY も同じ画面を持っているので、こちらの表示だけ消すとずれる。bash（readline）の Ctrl+L で消す
        let mut input = String::from("\x0c");
        if let Some(line) = agent.launch_line(&settings, false, extra_args) {
            input.push_str(&line);
        }
        let mut w = session.writer.lock().unwrap();
        w.write_all(input.as_bytes()).map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
        Ok(session.info())
    }

    pub fn resize(&self, id: &str, cols: u16, rows: u16) -> Result<(), String> {
        let session = self.get(id)?;
        let mut t = session.term.lock().unwrap();
        resize_locked(&session, &mut t, cols, rows);
        Ok(())
    }

    pub fn kill(&self, id: &str) -> Result<(), String> {
        let session = self.sessions.lock().unwrap().remove(id);
        if let Some(s) = session {
            let _ = s.killer.lock().unwrap().kill();
            s.term.lock().unwrap().sink = None;
            let mut active = self.active.lock().unwrap();
            if active.as_deref() == Some(id) {
                *active = None;
            }
            // s が破棄されると Job のハンドルが閉じられ、子孫プロセスもまとめて終了する
        }
        Ok(())
    }

    pub fn set_transcript(&self, id: &str, path: PathBuf) {
        if let Ok(session) = self.get(id) {
            *session.transcript.lock().unwrap() = Some(path);
        }
    }

    /// Codex で書き直して分かれた会話を追う。最初の会話から分かれると、Codex は元の会話の SessionEnd を送るが、
    /// エージェントは終わっていない。分かれる前に届いて「シェル」にしていたら戻す（後から届くものは hooks の側で除く）
    pub fn follow_fork<R: Runtime>(&self, app: &AppHandle<R>, id: &str, path: PathBuf) {
        let Ok(session) = self.get(id) else { return };
        *session.transcript.lock().unwrap() = Some(path);
        if session.state.lock().unwrap().status == Status::Shell {
            set_status(app, id, &session.state, Status::Idle, None);
        }
    }

    pub fn footer(&self, id: &str) -> Result<Vec<Vec<Span>>, String> {
        Ok(footer_lines(self.get(id)?.term.lock().unwrap().parser.screen()))
    }

    /// 出力の末尾（最後の空行を除いた max_lines 行）
    pub fn tail(&self, id: &str, max_lines: usize) -> Result<Vec<Vec<Span>>, String> {
        Ok(tail_lines(&mut self.get(id)?.term.lock().unwrap().parser, max_lines))
    }

    pub fn transcript(&self, id: &str) -> Result<Option<PathBuf>, String> {
        Ok(self.get(id)?.transcript.lock().unwrap().clone())
    }

    /// hooks から届いたイベントで状態を更新する
    pub fn apply_hook<R: Runtime>(&self, app: &AppHandle<R>, id: &str, event: &str, message: Option<String>) {
        let Ok(session) = self.get(id) else { return };
        session.hooks_seen.store(true, Ordering::Relaxed);
        session.answered.store(false, Ordering::Relaxed);
        let next = match event {
            "session_start" | "stop" => Status::Idle,
            "user_prompt_submit" | "pre_tool_use" => Status::Running,
            // メインの応答が終わったあとに裏のサブエージェントが動いても、指示待ちのままにする
            "subagent_tool" if session.state.lock().unwrap().status == Status::Idle => return,
            "subagent_tool" => Status::Running,
            "notification" => Status::Waiting,
            // 許可の確認を待っている間にも届くことがあるので、入力待ちは指示待ちに下げない
            "idle_prompt" if session.state.lock().unwrap().status == Status::Running => Status::Idle,
            "session_end" => Status::Shell,
            _ => return,
        };
        set_status(app, id, &session.state, next, message);
    }
}

/// 状態を更新し、変わったときだけフロントに知らせる。終了したセッションは変えない。
fn set_status<R: Runtime>(app: &AppHandle<R>, id: &str, state: &Mutex<StatusInfo>, next: Status, message: Option<String>) {
    let info = {
        let mut s = state.lock().unwrap();
        if s.status == Status::Exited {
            return;
        }
        let message = if next == Status::Waiting { message } else { None };
        if s.status == next && s.message == message {
            return;
        }
        *s = StatusInfo { status: next, since: now_ms(), message };
        s.clone()
    };
    let _ = app.emit("session-status", StatusEvent { id: id.to_string(), state: info });
}

/// 代替画面・アプリケーションカーソルキー・マウスの報告を戻し、カーソルを出して色を戻す。
/// 括弧付き貼り付けは bash もプロンプトのたびに入れるので触らない（終わらせた後に bash のプロンプトが先に出ると、ここで切ってしまう）
const TERM_RESET: &str = "\x1b[?1049l\x1b[?1l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?25h\x1b[0m";

/// セッションの bash より下のプロセスを終了させ、いなくなるまで待つ。bash は残す。
/// msys の bash が起動したプロセスは、間の fork のプロセスがすぐ終わるので Windows の親をたどれない。
/// そのため Job に入っているプロセスのうち、bash 以外をすべて終わらせる。
/// Git for Windows の `bin\bash.exe` は `usr\bin\bash.exe` を子として起動するだけのラッパーなので、その子も残す。
/// 再開の起動コマンドは `claude --continue || claude` の形なので、終了コード 0 で終わらせて || の後ろを起動させない。
/// 後から現れたプロセスは終わらせない（bash がプロンプトを出すときの fork や git を潰してしまう）
fn kill_descendants(root: u32, job: &Job) -> Result<(), String> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_exe(UpdateKind::OnlyIfNotSet));
    let root_pid = Pid::from_u32(root);
    let is_wrapper = sys
        .process(root_pid)
        .and_then(|p| p.exe())
        .and_then(|exe| Some(exe.parent()?.parent()?.join("usr").join("bin").join("bash.exe")))
        .is_some_and(|real| real.is_file());
    let mut keep = vec![root];
    if is_wrapper {
        let shell = sys
            .processes()
            .iter()
            .find(|(_, p)| p.parent() == Some(root_pid) && p.name().eq_ignore_ascii_case("bash.exe"))
            .ok_or("bash が見つかりません")?;
        keep.push(shell.0.as_u32());
    }
    let targets: Vec<u32> = job.pids().into_iter().filter(|p| !keep.contains(p)).collect();
    targets.iter().for_each(|&p| crate::job::terminate(p, 0));
    // 終わる前に起動のコマンドを書くと、終わりかけのエージェントが読んでしまう
    let deadline = now_ms() + 5000;
    loop {
        let alive = job.pids();
        if !targets.iter().any(|p| alive.contains(p)) {
            return Ok(());
        }
        if now_ms() > deadline {
            return Err("エージェントを終了できませんでした".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn color_code(c: vt100::Color) -> u32 {
    match c {
        vt100::Color::Default => 0,
        vt100::Color::Idx(i) => u32::from(i) + 1,
        vt100::Color::Rgb(r, g, b) => RGB_FLAG | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b),
    }
}

/// 表示中の画面（スクロール位置を含む）の 1 行。cursor_col はカーソルのある列
fn row_spans(screen: &vt100::Screen, row: u16, cols: u16, cursor_col: Option<u16>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else { break };
        if cell.is_wide_continuation() {
            continue;
        }
        let flags = [(cell.bold(), BOLD), (cell.dim(), DIM), (cell.italic(), ITALIC), (cell.underline(), UNDERLINE), (cell.inverse(), INVERSE), (cursor_col == Some(col), CURSOR)]
            .iter()
            .fold(0, |f, &(on, bit)| if on { f | bit } else { f });
        let (fg, bg) = (color_code(cell.fgcolor()), color_code(cell.bgcolor()));
        let text = if cell.has_contents() { cell.contents() } else { " " };
        match out.last_mut() {
            Some(s) if s.fg == fg && s.bg == bg && s.f == flags && flags & CURSOR == 0 => s.t.push_str(text),
            _ => out.push(Span { t: text.to_string(), fg, bg, f: flags }),
        }
    }
    // 行末の空白は、背景色や反転・カーソルが無ければ見えないので送らない
    while let Some(last) = out.last_mut() {
        if last.bg != 0 || last.f & (INVERSE | UNDERLINE | CURSOR) != 0 {
            break;
        }
        let kept = last.t.trim_end().len();
        if kept > 0 {
            last.t.truncate(kept);
            break;
        }
        out.pop();
    }
    out
}

/// スクロール履歴と画面を続けた、最後の max 行。最後の空行は除く（カーソルのある行までは残す）
fn tail_lines(parser: &mut vt100::Parser, max: usize) -> Vec<Vec<Span>> {
    let screen = parser.screen_mut();
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut out = Vec::new();
    // 必要な分だけ履歴を画面の高さずつめくる（history と同じ取り出し方）
    let mut offset = screen.scrollback_len().min(max);
    while offset > 0 {
        screen.set_scrollback(offset);
        let take = offset.min(usize::from(rows));
        out.extend((0..take as u16).map(|r| row_spans(screen, r, cols, None)));
        offset -= take;
    }
    screen.set_scrollback(0);
    let (cursor_row, cursor_col) = screen.cursor_position();
    let cursor_line = out.len() + usize::from(cursor_row);
    out.extend((0..rows).map(|r| row_spans(screen, r, cols, (r == cursor_row).then_some(cursor_col))));
    while out.len() > cursor_line + 1 && out.last().is_some_and(|r| r.is_empty()) {
        out.pop();
    }
    let start = out.len().saturating_sub(max);
    out.split_off(start)
}

const MAX_FOOTER: usize = 4;

/// 入力欄の枠の線（`────`、古い版の Claude Code は `╰───╯`）
fn is_rule(text: &str) -> bool {
    let t = text.trim();
    t.chars().filter(|&c| c == '─').count() >= 10 && t.chars().all(|c| "─╭╮╰╯".contains(c))
}

/// Claude Code が入力欄の下に出している行（ステータスライン・auto mode などのモードの表示）。
/// 会話の記録には残らないので画面から拾う。入力欄の下の線より下の、空でない行まで。線が無ければ空
fn footer_lines(screen: &vt100::Screen) -> Vec<Vec<Span>> {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let texts: Vec<String> = (0..rows).map(|r| screen.contents_between(r, 0, r, cols)).collect();
    let Some(rule) = texts.iter().rposition(|t| is_rule(t)) else { return Vec::new() };
    let Some(last) = texts.iter().rposition(|t| !t.trim().is_empty()).filter(|&l| l > rule) else { return Vec::new() };
    (rule + 1..=last).take(MAX_FOOTER).map(|r| row_spans(screen, r as u16, cols, None)).collect()
}

/// 画面より上に流れた行を古い順に返す。xterm.js のスクロール履歴に積めるよう、1 行ずつ改行で区切る
fn history(parser: &mut vt100::Parser) -> String {
    let screen = parser.screen_mut();
    let (rows, cols) = screen.size();
    let mut out = String::new();
    // 履歴を画面の高さずつめくり、各ページの先頭から未出力の行だけ取る
    let mut offset = screen.scrollback_len();
    while offset > 0 {
        screen.set_scrollback(offset);
        let take = offset.min(usize::from(rows.get()));
        for row in screen.rows_formatted(0, cols.get()).take(take) {
            out.push_str(&row);
            out.push_str("\x1b[m\r\n");
        }
        offset -= take;
    }
    screen.set_scrollback(0);
    out
}

fn resize_locked(session: &Session, t: &mut Term, cols: u16, rows: u16) {
    let (cols, rows) = (cols.max(10), rows.max(4));
    let (cur_rows, cur_cols) = t.parser.screen().size();
    if cur_rows.get() == rows && cur_cols.get() == cols {
        return;
    }
    t.parser.screen_mut().set_size(NonZero::new(rows).unwrap(), NonZero::new(cols).unwrap());
    t.seq += 1;
    t.resized_at = now_ms();
    let _ = session
        .master
        .lock()
        .unwrap()
        .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
}

#[cfg(test)]
mod tests {
    use super::{footer_lines, history, tail_lines, Span, Term, CURSOR, DIM};
    use std::num::NonZero;

    #[test]
    fn history_lists_scrolled_off_rows_oldest_first() {
        let mut p = vt100::Parser::new(NonZero::new(3).unwrap(), NonZero::new(20).unwrap(), 100);
        assert_eq!(history(&mut p), "");
        for i in 1..=7 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        // 3 行の画面に line6, line7 と空行が残り、line1〜5 が履歴に流れている
        let plain: Vec<String> = history(&mut p).split("\r\n").map(|l| l.replace("\x1b[m", "")).collect();
        assert_eq!(plain, ["line1", "line2", "line3", "line4", "line5", ""]);
        assert_eq!(p.screen().scrollback(), 0);
    }

    fn text(lines: Vec<Vec<Span>>) -> Vec<String> {
        lines.into_iter().map(|l| l.into_iter().map(|s| s.t).collect()).collect()
    }

    #[test]
    fn tail_includes_scrollback() {
        let mut p = vt100::Parser::new(NonZero::new(3).unwrap(), NonZero::new(20).unwrap(), 100);
        for i in 1..=7 {
            p.process(format!("line{i}\r\n").as_bytes());
        }
        // 最後の行はカーソルだけの行
        assert_eq!(text(tail_lines(&mut p, 100)), ["line1", "line2", "line3", "line4", "line5", "line6", "line7", " "]);
        assert_eq!(text(tail_lines(&mut p, 4)), ["line5", "line6", "line7", " "]);
        assert_eq!(p.screen().scrollback(), 0);
    }

    #[test]
    fn tail_keeps_colors_and_marks_the_cursor() {
        let mut p = vt100::Parser::new(NonZero::new(3).unwrap(), NonZero::new(20).unwrap(), 0);
        p.process("\x1b[31mred\x1b[m \x1b[2mhint\x1b[m\r\n> 日本".as_bytes());
        let lines = tail_lines(&mut p, 10);
        assert_eq!(lines[0], [
            Span { t: "red".into(), fg: 2, bg: 0, f: 0 },
            Span { t: " ".into(), fg: 0, bg: 0, f: 0 },
            Span { t: "hint".into(), fg: 0, bg: 0, f: DIM },
        ]);
        // 全角文字の 2 マス目は飛ばし、カーソルはその次のマスに付く
        assert_eq!(lines[1], [Span { t: "> 日本".into(), fg: 0, bg: 0, f: 0 }, Span { t: " ".into(), fg: 0, bg: 0, f: CURSOR }]);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn footer_is_below_the_input_rule() {
        let mut p = vt100::Parser::new(NonZero::new(8).unwrap(), NonZero::new(30).unwrap(), 0);
        let rule = "─".repeat(30);
        p.process(format!("● 返事\r\n{rule}\r\n> \r\n{rule}\r\n  opus | tower\r\n  ▶▶ auto mode on").as_bytes());
        assert_eq!(text(footer_lines(p.screen())), ["  opus | tower", "  ▶▶ auto mode on"]);

        // 線が無い画面（シェルや Codex）では出さない
        let mut p = vt100::Parser::new(NonZero::new(4).unwrap(), NonZero::new(30).unwrap(), 0);
        p.process(b"$ ls\r\nfoo");
        assert!(footer_lines(p.screen()).is_empty());
    }

    #[test]
    fn shrinking_through_a_wide_char_does_not_panic() {
        // vt100 0.16 は、縮めて右端で切れた全角文字の上に書くと範囲外アクセスで落ちた
        let mut p = vt100::Parser::new(NonZero::new(24).unwrap(), NonZero::new(52).unwrap(), 0);
        p.process("日本語".repeat(20).as_bytes());
        p.screen_mut().set_size(NonZero::new(24).unwrap(), NonZero::new(43).unwrap());
        p.process(b"[1;43Hx");
        assert!(p.screen().rows(0, 43).next().unwrap().ends_with('x'));
    }

    #[test]
    fn utf8_split_across_reads() {
        let mut t = Term { parser: vt100::Parser::new(NonZero::new(24).unwrap(), NonZero::new(80).unwrap(), 0), sink: None, carry: Vec::new(), seq: 0, resized_at: 0 };
        let bytes = "日本語テキスト".as_bytes();
        let mut out = String::new();
        // 1バイトずつ届いても文字化けしない
        for b in bytes {
            out.push_str(&t.decode(std::slice::from_ref(b)));
        }
        assert_eq!(out, "日本語テキスト");
        assert!(t.carry.is_empty());
    }
}
