//! エージェントの会話の記録（Claude Code は ~/.claude/projects/<dir>/<session>.jsonl、Codex は
//! ~/.codex/sessions/…/rollout-*.jsonl、Copilot CLI は ~/.copilot/session-state/<session>/events.jsonl）を読んで、
//! 画面に出す形に縮める。
//! 記録の形式は公開された仕様ではないので、知らない種類の行は読み飛ばし、読めない行があっても止めない。

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use serde_json::Value;

/// 初めて開くときに読む末尾の大きさ。長い会話の記録は数十 MB になるので、全部は読まない
const INITIAL_TAIL: u64 = 2 << 20;
const MAX_TEXT: usize = 4000;
const MAX_RESULT: usize = 400;
const MAX_TOOL_INPUT: usize = 200;
/// 会話の表示に渡す、1 回の編集の差分の行数の上限
const MAX_DIFF_LINES: usize = 400;
/// 前の枝を見るときに出す行の上限（古いほうを捨てる）
const MAX_FORK_ENTRIES: usize = 3000;
/// base64 の文字数。これより大きい画像は、表示が重くなるので出さない（スクリーンショットは数百 KB ほど）
const MAX_IMAGE: usize = 4 << 20;
const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    User,
    Assistant,
    Command,
    Tool,
    Result,
}

#[derive(Serialize, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub text: String,
    pub tool: Option<String>,
    /// ツールの呼び出しと結果を結び付ける ID
    pub id: Option<String>,
    pub error: bool,
    /// 貼り付けた画像や、ツールが読んだ画像（data URL）
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
    /// 記録の時刻（ISO 8601）。依頼ごとにかかった時間を出すのに使う
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// ツールの結果の要約（「42 行」「3 件」など）。結果の行だけに付く
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// ファイルを変えたツールの結果の、変えたファイルと増えた行・減った行
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Change>,
    /// 予定のツール（TodoWrite・TaskCreate・TaskUpdate）の入力。会話の表示が予定の一覧を組み立てる
    #[serde(skip_serializing_if = "Option::is_none")]
    pub todo: Option<Value>,
    /// 人の発言の行の uuid。巻き戻して書き直した発言（枝分かれ）を見分けるのに使う
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Change {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    /// 統一形式（@@ の見出しと +・-・空白で始まる行）の差分。長いものは MAX_DIFF_LINES で切る
    pub diff: String,
}

#[derive(Serialize)]
pub struct Chunk {
    /// 今の記録ファイル。まだ SessionStart が届いていなければ None
    pub path: Option<String>,
    /// 次に読むときに渡す位置（読んだ最後の改行の次）
    pub offset: u64,
    /// 呼び出し側が持っている表示を捨てて、entries だけにする
    pub reset: bool,
    pub entries: Vec<Entry>,
    /// reset のとき、読みはじめた位置（行の頭）。前の会話を読み足すときは、ここより前から読み直す
    pub start: u64,
    /// reset のとき、表示しきれなかった前の会話があるか（ファイルの途中から読んだか、limit で古いものを捨てたか）
    pub more: bool,
    /// 読んだところまでの最後の行の uuid。次に続きを読むときに渡すと、巻き戻し（枝分かれ）に気づける
    pub tip: Option<String>,
}

pub fn path_from_hook(body: &str) -> Option<PathBuf> {
    let v: Value = serde_json::from_str(body.trim_start_matches('\u{feff}')).ok()?;
    let path = match v.get("transcript_path").or_else(|| v.get("transcriptPath")).and_then(Value::as_str) {
        Some(p) => PathBuf::from(p),
        // Copilot CLI の sessionStart は記録の場所を持たず、セッション ID だけを渡す
        // （https://docs.github.com/en/copilot/reference/copilot-cli-reference/cli-hooks-reference）
        None => copilot_events(v.get("sessionId")?.as_str()?)?,
    };
    (path.is_absolute() && path.extension().is_some_and(|e| e == "jsonl")).then_some(path)
}

/// Copilot CLI は会話を `~/.copilot/session-state/<セッションID>/events.jsonl` に残す（公開された仕様ではない）
fn copilot_events(id: &str) -> Option<PathBuf> {
    if !crate::history::valid_id(id) {
        return None;
    }
    Some(crate::hooks::home_dir("COPILOT_HOME", ".copilot")?.join("session-state").join(id).join("events.jsonl"))
}

#[derive(Serialize, Debug)]
pub struct Subagent {
    pub id: String,
    /// 呼び出したときの説明（Agent ツールの description）
    pub description: String,
    pub agent_type: Option<String>,
    /// 本体の会話で、このサブエージェントを呼び出した Agent ツールの呼び出しの ID
    pub tool_use_id: Option<String>,
    /// 記録ファイルを最後に書き換えた時刻（UNIX 時間のミリ秒）
    pub modified: u64,
    /// 本体の記録から分かった、まだ動いているか。呼び出しが読んだ範囲より前で分からなければ None
    pub running: Option<bool>,
}

/// Claude Code は、サブエージェントの会話を本体の記録の隣の `<セッションID>/subagents/agent-<ID>.jsonl` に残し、
/// 呼び出しの説明を `agent-<ID>.meta.json` に書く（どちらも公開された仕様ではない）
fn subagent_dir(main: &Path) -> PathBuf {
    main.with_extension("").join("subagents")
}

/// ID は英数字だけを受け付け、本体の記録の隣のフォルダの外を指させない
pub fn subagent_path(main: &Path, agent: &str) -> Result<PathBuf, String> {
    if agent.is_empty() || !agent.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("サブエージェントの ID として使えません: {agent}"));
    }
    Ok(subagent_dir(main).join(format!("agent-{agent}.jsonl")))
}

/// 新しく書き換えられた順。Codex など、サブエージェントの記録が無ければ空
pub fn subagents(main: &Path) -> Vec<Subagent> {
    let Ok(dir) = std::fs::read_dir(subagent_dir(main)) else { return Vec::new() };
    let (calls, launched) = {
        let scans = SHELL_SCANS.get_or_init(Default::default);
        let mut scans = scans.lock().unwrap_or_else(|e| e.into_inner());
        let scan = scans.entry(main.to_path_buf()).or_default();
        scan_shells(main, scan);
        (scan.agent_calls.clone(), scan.agents.clone())
    };
    let mut out: Vec<Subagent> = dir
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
            if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
            let meta_path = e.path().with_extension("meta.json");
            let meta: Value = std::fs::read(&meta_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
            let text = |k: &str| meta.get(k).and_then(Value::as_str).map(String::from);
            let tool_use_id = text("toolUseId");
            // 終わると meta.json に finished が付く。付く前は、本体の記録で、裏で動かしたものは終わった知らせまで、
            // そうでないものは呼び出しの結果が届くまで動いているとみなす（どれも公開された仕様ではない）。
            // 終わったあとに続きを頼まれると、finished が付いたまま記録が書き足されるので、記録のほうが新しければ記録の終わりで見る
            let meta_modified = std::fs::metadata(&meta_path).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
            let resumed = meta_modified.is_some_and(|m| modified > m.as_millis() as u64 + RESUME_SKEW_MS);
            let finished = meta.get("finished").and_then(Value::as_bool) == Some(true) && !resumed;
            let running = if finished {
                Some(false)
            } else if resumed {
                working(&e.path())
            } else {
                launched
                    .get(id)
                    .map(|s| s == "running")
                    .or_else(|| tool_use_id.as_ref().and_then(|t| calls.get(t).copied()))
                    // スキルの中で動かしたものなど、本体の記録に呼び出しが無いものは、自分の記録の終わりで見る。
                    // 途中で落ちたものは結果を待ったまま記録が終わっているので、長く書き換わっていなければ終わったとみなす
                    .or_else(|| working(&e.path()).map(|w| w && crate::session::now_ms().saturating_sub(modified) < STALE_AGENT_MS))
            };
            Some(Subagent {
                id: id.to_string(),
                description: text("description").unwrap_or_default(),
                agent_type: text("agentType"),
                tool_use_id,
                modified,
                running,
            })
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.modified));
    out
}

/// finished を書いたあとに記録が書き足されたとみなすまでの差（同時に書かれても、時刻は少しずれる）
const RESUME_SKEW_MS: u64 = 3000;
const AGENT_TAIL: u64 = 256 << 10;
const STALE_AGENT_MS: u64 = 60 * 60 * 1000;

/// サブエージェントの記録の終わりから、まだ動いているか。最後の行が返事の終わり（ツールを呼ばない返事）なら終わっている。
/// ツールを呼んで結果を待っているか、結果や指示を受けて考えている途中なら動いている。読めなければ None
fn working(path: &Path) -> Option<bool> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(AGENT_TAIL))).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let last = buf
        .split(|&b| b == b'\n')
        .rev()
        .filter_map(|l| serde_json::from_slice::<Value>(l).ok())
        .find(|v| matches!(v.get("type").and_then(Value::as_str), Some("assistant" | "user")))?;
    if last.get("type").and_then(Value::as_str) == Some("user") {
        return Some(true);
    }
    let calls_tool = last.pointer("/message/content").and_then(Value::as_array).is_some_and(|c| c.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use")));
    Some(calls_tool || last.pointer("/message/stop_reason").and_then(Value::as_str) == Some("tool_use"))
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Shell {
    /// Claude Code が付けるタスクの ID（出力ファイルの名前にもなる）
    pub id: String,
    pub tool_use_id: String,
    pub description: String,
    pub command: String,
    /// running / completed / failed / killed / stopped。終わった知らせが記録に無いあいだは running
    pub status: String,
    /// 呼び出しの記録の時刻（ISO 8601）
    pub started: String,
    #[serde(skip)]
    output: Option<String>,
}

#[derive(Default)]
struct ShellScan {
    offset: u64,
    /// まだ結果の届いていない、裏で動かす Bash の呼び出し（ID → 説明・コマンド・時刻）
    calls: HashMap<String, (String, String, String)>,
    shells: Vec<Shell>,
    /// サブエージェントの呼び出し（Agent ツールの ID → 結果がまだ届いていないか）
    agent_calls: HashMap<String, bool>,
    /// 裏で動かしたサブエージェント（ID → running / completed / failed / killed など）
    agents: HashMap<String, String>,
}

/// 記録は長いと数十 MB になるので、前回読んだところから先だけを読む
static SHELL_SCANS: OnceLock<Mutex<HashMap<PathBuf, ShellScan>>> = OnceLock::new();
/// 初めて読むときに見る末尾の大きさ。これより前に始めたシェルは、もう終わっているとみなす
const SHELL_INITIAL_TAIL: u64 = 16 << 20;
const SHELL_OUTPUT_TAIL: u64 = 64 << 10;

/// Claude Code が裏で動かすシェル（Bash の run_in_background）。新しく始めた順。
/// 呼び出し（tool_use）・始まった知らせ（toolUseResult.backgroundTaskId）・終わった知らせ（<task-notification>）・
/// TaskStop の結果（toolUseResult.task_id）を
/// 本体の記録から拾う（どれも公開された仕様ではない）。サブエージェントが動かしたものは数えない
pub fn shells(main: &Path) -> Vec<Shell> {
    let scans = SHELL_SCANS.get_or_init(Default::default);
    let mut scans = scans.lock().unwrap_or_else(|e| e.into_inner());
    let scan = scans.entry(main.to_path_buf()).or_default();
    scan_shells(main, scan);
    scan.shells.iter().rev().cloned().collect()
}

fn scan_shells(main: &Path, scan: &mut ShellScan) {
    let Ok(mut file) = std::fs::File::open(main) else { return };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return };
    if len < scan.offset {
        *scan = ShellScan::default();
    }
    let fresh = scan.offset == 0;
    let start = if fresh { len.saturating_sub(SHELL_INITIAL_TAIL) } else { scan.offset };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if file.take(len - start).read_to_end(&mut buf).is_err() {
        return;
    }
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let begin = if fresh && start > 0 { buf[..end].iter().position(|&b| b == b'\n').map_or(end, |i| i + 1) } else { 0 };
    for line in buf[begin..end].split(|&b| b == b'\n') {
        shell_line(line, scan);
    }
    scan.offset = start + end as u64;
}

fn shell_line(line: &[u8], scan: &mut ShellScan) {
    let has = |s: &str| line.windows(s.len()).any(|w| w == s.as_bytes());
    let (call, started, notice) = (has("\"run_in_background\":true"), has("\"backgroundTaskId\""), has("<task-notification>"));
    let stop = has("Successfully stopped task");
    let agent_call = has("\"name\":\"Agent\"") || has("\"name\":\"Task\"");
    let agent_result = has("\"tool_result\"") && scan.agent_calls.iter().any(|(id, open)| *open && has(id));
    if !(call || started || notice || stop || agent_call || agent_result) {
        return;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return };
    if v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
        return;
    }
    let str_at = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or("").to_string();
    let blocks = || v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
    if agent_call && v.get("type").and_then(Value::as_str) == Some("assistant") {
        for b in blocks() {
            let name = b.get("name").and_then(Value::as_str);
            if b.get("type").and_then(Value::as_str) == Some("tool_use") && matches!(name, Some("Agent" | "Task")) {
                if let Some(id) = b.get("id").and_then(Value::as_str) {
                    scan.agent_calls.insert(id.to_string(), true);
                }
            }
        }
    }
    if agent_result && v.get("type").and_then(Value::as_str) == Some("user") {
        for b in blocks() {
            let Some(tool) = b.get("tool_use_id").and_then(Value::as_str) else { continue };
            let Some(open) = scan.agent_calls.get_mut(tool) else { continue };
            *open = false;
            // 裏で動かすと、結果は始めた知らせ（async_launched）になる
            let r = v.get("toolUseResult");
            let flag = |k: &str| r.and_then(|r| r.get(k)).and_then(Value::as_bool).unwrap_or(false);
            if let Some(agent) = r.and_then(|r| r.get("agentId")).and_then(Value::as_str).filter(|_| flag("isAsync") || flag("background")) {
                scan.agents.entry(agent.to_string()).or_insert_with(|| "running".into());
            }
        }
    }
    if call && v.get("type").and_then(Value::as_str) == Some("assistant") {
        for b in v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
            let input = b.get("input");
            let background = input.and_then(|i| i.get("run_in_background")).and_then(Value::as_bool).unwrap_or(false);
            if b.get("type").and_then(Value::as_str) != Some("tool_use") || b.get("name").and_then(Value::as_str) != Some("Bash") || !background {
                continue;
            }
            let field = |k: &str| input.and_then(|i| i.get(k)).and_then(Value::as_str).unwrap_or("").to_string();
            let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            scan.calls.insert(id, (field("description"), field("command"), str_at("/timestamp")));
        }
    }
    // TaskStop で止めたシェルには、終わった知らせが記録に残らない
    if stop && v.get("type").and_then(Value::as_str) == Some("user") && str_at("/toolUseResult/message").starts_with("Successfully stopped task") {
        let task = str_at("/toolUseResult/task_id");
        if let Some(s) = scan.shells.iter_mut().find(|s| s.id == task) {
            s.status = "killed".into();
        }
        if let Some(a) = scan.agents.get_mut(&task) {
            *a = "killed".into();
        }
    }
    if started {
        let Some(task) = v.pointer("/toolUseResult/backgroundTaskId").and_then(Value::as_str) else { return };
        let block = v.pointer("/message/content/0");
        let tool_use_id = block.and_then(|b| b.get("tool_use_id")).and_then(Value::as_str).unwrap_or("").to_string();
        let text = block.and_then(|b| b.get("content")).and_then(Value::as_str).unwrap_or("");
        let output = text
            .split_once("Output is being written to: ")
            .and_then(|(_, rest)| rest.find(".output").map(|i| rest[..i + ".output".len()].to_string()));
        let (description, command, started) = scan.calls.remove(&tool_use_id).unwrap_or_default();
        if !scan.shells.iter().any(|s| s.id == task) {
            scan.shells.push(Shell {
                id: task.to_string(),
                tool_use_id,
                description,
                command,
                status: "running".into(),
                started: if started.is_empty() { str_at("/timestamp") } else { started },
                output,
            });
        }
    }
    if notice {
        // 知らせは待ち行列への出し入れ（queue-operation）と、会話への差し込み（queued_command）の両方に残る。
        // ツールの結果の文章に紛れた同じ文字列（記録を grep した結果など）は拾わない
        let text = match v.get("type").and_then(Value::as_str) {
            Some("queue-operation") => str_at("/content"),
            Some("attachment") => str_at("/attachment/prompt"),
            _ => return,
        };
        if !text.starts_with("<task-notification>") {
            return;
        }
        let tag = |name: &str| {
            let open = format!("<{name}>");
            let close = format!("</{name}>");
            let (_, rest) = text.split_once(&open)?;
            rest.split_once(&close).map(|(inner, _)| inner.trim().to_string())
        };
        if let (Some(task), Some(status)) = (tag("task-id"), tag("status")) {
            if let Some(a) = scan.agents.get_mut(&task) {
                a.clone_from(&status);
            }
            if let Some(s) = scan.shells.iter_mut().find(|s| s.id == task) {
                s.status = status;
            }
        }
    }
}

#[derive(Serialize)]
pub struct ShellOutput {
    pub text: String,
    /// 長いので末尾だけを返した
    pub truncated: bool,
}

pub fn shell_output(main: &Path, task: &str) -> Result<ShellOutput, String> {
    let shell = shells(main).into_iter().find(|s| s.id == task).ok_or("このシェルの記録が見つかりません")?;
    // 記録に書かれた場所なので、ローカルのドライブにある、このタスクの出力ファイルだけを開く
    let path = shell
        .output
        .as_deref()
        .and_then(crate::git::local_target)
        .filter(|p| p.is_absolute() && p.file_name().is_some_and(|n| n.to_string_lossy() == format!("{task}.output")))
        .ok_or("このシェルの出力の場所が分かりません")?;
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ShellOutput { text: String::new(), truncated: false }),
        Err(e) => return Err(format!("シェルの出力を開けませんでした: {e}")),
    };
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let start = len.saturating_sub(SHELL_OUTPUT_TAIL);
    file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let begin = if start > 0 { buf.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1) } else { 0 };
    Ok(ShellOutput { text: String::from_utf8_lossy(&buf[begin..]).into_owned(), truncated: start > 0 })
}

/// `known` は呼び出し側が読んでいたファイルで、今のファイルと違えば最初から（長ければ末尾から）読み直す。
/// `limit` を渡すと、新しい方からその数だけ返す（呼び出し側が表示しきれない分を送らないため）。
/// `sidechain` はサブエージェントの記録を読むとき。サブエージェントの行には isSidechain が付いていて、
/// 本体の記録に混ざっている古い版のものは読み飛ばす。
/// `from` を渡すと、その位置（の次の行の頭）から読み直す（前の会話を読み足すとき）。
/// `tip` は前回の Chunk の tip。続きに、それにつながらない発言があれば、巻き戻されたとみなして読み直す
pub fn read(current: Option<PathBuf>, known: Option<String>, offset: u64, limit: Option<usize>, sidechain: bool, from: Option<u64>, tip: Option<String>) -> Result<Chunk, String> {
    let Some(path) = current else {
        return Ok(Chunk { path: None, offset: 0, reset: true, entries: Vec::new(), start: 0, more: false, tip: None });
    };
    let path_str = path.to_string_lossy().into_owned();
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        // 起動直後は、最初の発言まで記録ファイルが作られない
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Chunk { path: Some(path_str), offset: 0, reset: true, entries: Vec::new(), start: 0, more: false, tip: None });
        }
        Err(e) => return Err(format!("会話の記録を開けませんでした: {e}")),
    };
    let len = file.metadata().map_err(|e| e.to_string())?.len();
    let reset = from.is_some() || known.as_deref() != Some(path_str.as_str()) || offset > len;
    let (start, skip_partial) = match from {
        Some(f) => (f.min(len), f.min(len) > 0),
        None if !reset => (offset, false),
        None if len > INITIAL_TAIL => (len - INITIAL_TAIL, true),
        None => (0, false),
    };
    file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    file.take(len - start).read_to_end(&mut buf).map_err(|e| e.to_string())?;

    // 書きかけの最後の行は次に回す
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let begin = if skip_partial { buf[..end].iter().position(|&b| b == b'\n').map_or(end, |i| i + 1) } else { 0 };
    let mut lines: Vec<Value> = buf[begin..end]
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|v| sidechain || !v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    if !reset && branched(&lines, tip.as_deref()) {
        return read(Some(path), None, 0, limit, sidechain, None, None);
    }
    if reset {
        lines = current_branch(lines);
    }
    if start + begin as u64 == 0 {
        if let Some(prefix) = lines.first().and_then(|first| fork_prefix(&path, first, 0)) {
            lines.splice(0..0, prefix);
        }
    }
    let new_tip = lines.iter().rev().find_map(|v| uuid(v)).map(String::from).or(tip);
    let mut entries: Vec<Entry> = lines.iter().flat_map(entries_of).collect();
    let dropped = limit.map_or(0, |limit| entries.len().saturating_sub(limit));
    entries.drain(..dropped);
    let head = start + begin as u64;
    Ok(Chunk { path: Some(path_str), offset: start + end as u64, reset, entries, start: head, more: head > 0 || dropped > 0, tip: new_tip })
}

/// 巻き戻して書き直した発言の組。同じ親から出た発言を古い順に並べ、2 つ以上あるものだけ。
/// 巻き戻すと、次の発言は戻った先の行（書き直した発言の親）を親にして書き足される（Claude Code）
pub fn forks(path: &Path) -> Vec<Vec<String>> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let mut groups: Vec<(Option<String>, Vec<String>)> = Vec::new();
    for v in text.lines().filter(|l| l.contains("\"user\"")).filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if !is_prompt(&v) || v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let Some(id) = uuid(&v) else { continue };
        let p = parent(&v).map(String::from);
        match groups.iter_mut().find(|(g, _)| *g == p) {
            Some((_, ids)) => ids.push(id.to_string()),
            None => groups.push((p, vec![id.to_string()])),
        }
    }
    groups.into_iter().map(|(_, ids)| ids).filter(|ids| ids.len() > 1).collect()
}

/// 発言 prompt を通る枝を、その枝でいちばん新しい行まで読む。前の枝を見るためで、続きは読まない
pub fn read_fork(path: &Path, prompt: &str) -> Result<Chunk, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("会話の記録を開けませんでした: {e}"))?;
    let lines: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| !v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false))
        .collect();
    // 記録は古い順なので、前から 1 回なめれば prompt の子孫をすべて拾える
    let mut below = std::collections::HashSet::new();
    let mut leaf = None;
    for v in &lines {
        let Some(id) = uuid(v) else { continue };
        if id == prompt || parent(v).is_some_and(|p| below.contains(p)) {
            below.insert(id.to_string());
            leaf = Some(id.to_string());
        }
    }
    let leaf = leaf.ok_or("その発言は記録に見つかりません")?;
    let lines = branch_to(lines, Some(&leaf));
    let mut entries: Vec<Entry> = lines.iter().flat_map(entries_of).collect();
    let dropped = entries.len().saturating_sub(MAX_FORK_ENTRIES);
    entries.drain(..dropped);
    Ok(Chunk { path: Some(path.to_string_lossy().into_owned()), offset: text.len() as u64, reset: true, entries, start: 0, more: dropped > 0, tip: Some(leaf) })
}

/// Codex で前のメッセージを書き直すと、会話は新しい記録ファイルに分かれる。分かれた記録は分かれる前の行を持たず、
/// 最初の session_meta に元の記録の ID と、元の記録のどの行（ordinal）の手前で分かれたかだけを持つ
fn forked_from(first: &Value) -> Option<(&str, u64)> {
    if first.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let p = first.get("payload")?;
    Some((p.get("forked_from_id")?.as_str()?, p.get("forked_from_ordinal_exclusive")?.as_u64()?))
}

const FORK_DEPTH: usize = 8;

/// 分かれた記録の前に置く、元の記録の分かれる前の行（元の記録がさらに分かれたものなら、その元もたどる）
fn fork_prefix(path: &Path, first: &Value, depth: usize) -> Option<Vec<Value>> {
    let (id, before) = forked_from(first)?;
    if depth >= FORK_DEPTH {
        return None;
    }
    let file = codex_file(sessions_root(path)?, id)?;
    let text = std::fs::read_to_string(&file).ok()?;
    let mut lines: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("ordinal").and_then(Value::as_u64).is_some_and(|o| o < before))
        .collect();
    if let Some(prefix) = lines.first().and_then(|f| fork_prefix(&file, f, depth + 1)) {
        lines.splice(0..0, prefix);
    }
    Some(lines)
}

/// Codex の記録は `sessions/年/月/日/rollout-…-<ID>.jsonl` に置かれる
fn sessions_root(path: &Path) -> Option<&Path> {
    let root = path.ancestors().nth(4)?;
    (root.file_name()? == "sessions").then_some(root)
}

/// 日のフォルダ（新しい順）
pub(crate) fn day_dirs(root: &Path) -> Vec<PathBuf> {
    let mut days: Vec<PathBuf> = read_dirs(root).iter().flat_map(|y| read_dirs(y)).flat_map(|m| read_dirs(&m)).collect();
    days.sort();
    days.reverse();
    days
}

pub(crate) fn jsonl_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
}

fn read_dirs(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()
}

fn codex_file(root: &Path, id: &str) -> Option<PathBuf> {
    let name = format!("-{id}.jsonl");
    day_dirs(root).iter().flat_map(|d| jsonl_in(d)).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().ends_with(&name)))
}

pub(crate) fn first_line(path: &Path) -> Option<Value> {
    use std::io::BufRead;
    let mut line = String::new();
    std::io::BufReader::new(open_rollout(path)?).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

/// Codex の会話の記録。Codex は閉じた会話の記録を zstd で圧縮して「.jsonl.zst」に置き換える
pub(crate) fn rollouts_in(dir: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| {
        let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
    })
}

/// 記録を頭から読む。圧縮したものは展開しながら読む
pub(crate) fn open_rollout(path: &Path) -> Option<Box<dyn Read>> {
    let file = std::fs::File::open(path).ok()?;
    if path.extension().is_some_and(|e| e == "zst") {
        return Some(Box::new(ruzstd::decoding::StreamingDecoder::new(file).ok()?));
    }
    Some(Box::new(file))
}

/// 記録をまとめて読む。壊れた圧縮のファイルで読み続けないよう、max バイトで切る
pub(crate) fn read_rollout(path: &Path, max: u64) -> Option<String> {
    let mut buf = Vec::new();
    open_rollout(path)?.take(max).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Codex の会話 path から分かれた記録のうち、いちばん新しいもの。書き直したあとの会話を追うのに使う。
/// 分かれた記録は書き直した日に作られるので、新しい日から 2 日分だけ探す
pub fn codex_fork(path: &Path) -> Option<PathBuf> {
    let id = first_line(path)?.pointer("/payload/id")?.as_str()?.to_string();
    let mut found: Vec<PathBuf> = day_dirs(sessions_root(path)?)
        .iter()
        .take(2)
        .flat_map(|d| jsonl_in(d))
        .filter(|p| first_line(p).as_ref().and_then(forked_from).is_some_and(|(from, _)| from == id))
        .collect();
    found.sort();
    found.pop()
}

fn uuid(v: &Value) -> Option<&str> {
    v.get("uuid").and_then(Value::as_str)
}

/// 親の行。要約（compact）の区切りは親を持たないので、元の親（logicalParentUuid）をたどる
fn parent(v: &Value) -> Option<&str> {
    v.get("parentUuid").and_then(Value::as_str).or_else(|| v.get("logicalParentUuid").and_then(Value::as_str))
}

/// 人が書いた発言（ツールの結果やメタ情報ではない）。画像を付けた発言は中身が配列になる
fn is_prompt(v: &Value) -> bool {
    let content = v.pointer("/message/content");
    let written = match content {
        Some(Value::String(_)) => true,
        Some(Value::Array(items)) => {
            !items.is_empty() && items.iter().all(|i| i.get("type").and_then(Value::as_str) != Some("tool_result"))
        }
        _ => false,
    };
    v.get("type").and_then(Value::as_str) == Some("user") && written && !v.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
}

/// 続きの行に、それまでの最後の行（tip）につながらない発言があるか。
/// 巻き戻すと、記録の行は消えずに残ったまま、次の発言が戻った先の行を親にして書き足される（Claude Code）。
/// ツールの結果は呼び出しの行を親にするので、すぐ前の行が親とは限らない。発言だけで確かめる
fn branched(lines: &[Value], tip: Option<&str>) -> bool {
    let mut last = tip.map(String::from);
    for v in lines {
        let Some(id) = uuid(v) else { continue };
        if is_prompt(v) && last.is_some() && parent(v) != last.as_deref() {
            return true;
        }
        last = Some(id.to_string());
    }
    false
}

/// 巻き戻しで捨てられた枝を除き、今の会話の行だけを残す。最後の行から親をたどった行と、
/// そこから発言以外の行だけでつながる行（並列に呼んだツールの結果など、たどった道から外れる行）を残す。
/// 捨てられた枝は発言から始まるので、ここで外れる。uuid の無い行（Codex など）はそのまま残す
fn current_branch(lines: Vec<Value>) -> Vec<Value> {
    let leaf = lines.iter().rev().find_map(|v| uuid(v)).map(String::from);
    branch_to(lines, leaf.as_deref())
}

/// leaf の行から親をたどった枝の行だけを残す（current_branch の、終わりの行を選べる形）
fn branch_to(lines: Vec<Value>, leaf: Option<&str>) -> Vec<Value> {
    let by_id: std::collections::HashMap<&str, &Value> = lines.iter().filter_map(|v| Some((uuid(v)?, v))).collect();
    let mut on = std::collections::HashSet::new();
    let mut at = leaf;
    while let Some(id) = at {
        if !on.insert(id.to_string()) {
            break;
        }
        at = by_id.get(id).and_then(|v| parent(v));
    }
    if on.is_empty() {
        return lines;
    }
    // 記録は古い順なので、親は子より前に出てくる。前から 1 回なめれば、つながる行をすべて拾える
    let mut keep = Vec::with_capacity(lines.len());
    for v in lines {
        let Some(id) = uuid(&v).map(String::from) else {
            keep.push(v);
            continue;
        };
        if on.contains(&id) || (!is_prompt(&v) && parent(&v).is_some_and(|p| on.contains(p))) {
            on.insert(id);
            keep.push(v);
        }
    }
    keep
}

pub(crate) fn entries_of(v: &Value) -> Vec<Entry> {
    if v.get("step_index").is_some() {
        let mut entries = antigravity_entries(v);
        let at = v.get("created_at").and_then(Value::as_str);
        for e in &mut entries {
            e.at = at.map(String::from);
        }
        return entries;
    }
    // Copilot CLI の行の type は「user.message」のように「.」で区切る。Claude Code にも data を持つ行（progress）がある
    if let (Some(t), Some(d)) = (v.get("type").and_then(Value::as_str).filter(|t| t.contains('.')), v.get("data")) {
        let mut entries = copilot_entries(t, d);
        let at = v.get("timestamp").and_then(Value::as_str);
        for e in &mut entries {
            e.at = at.map(String::from);
        }
        return entries;
    }
    if v.get("isMeta").and_then(Value::as_bool).unwrap_or(false) {
        return typed_skill(v).into_iter().collect();
    }
    // 文脈が足りなくなったときの要約（compact）は人の発言として残るが、Claude Code が書いたものなので区切りだけを出す
    if v.get("isCompactSummary").and_then(Value::as_bool).unwrap_or(false) {
        let mut e = entry(Kind::Command, "会話を要約して続けています（compact）".into());
        e.at = v.get("timestamp").and_then(Value::as_str).map(String::from);
        return vec![e];
    }
    if v.get("type").and_then(Value::as_str) == Some("response_item") {
        return v.get("payload").map(codex_entries).unwrap_or_default();
    }
    let content = v.pointer("/message/content");
    let mut entries = match (v.get("type").and_then(Value::as_str), content) {
        (Some("user"), Some(Value::String(s))) => user_text(s).into_iter().collect(),
        (Some("user"), Some(Value::Array(blocks))) => merge_user_images(blocks.iter().filter_map(user_block).collect()),
        (Some("assistant"), Some(Value::Array(blocks))) => blocks.iter().filter_map(assistant_block).collect(),
        // 作業中に送った指示は、区切りで渡されると user の行ではなく queued_command として残る（Claude Code）
        (Some("attachment"), _) if v.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command")
            && v.pointer("/attachment/origin/kind").and_then(Value::as_str) == Some("human") =>
        {
            v.pointer("/attachment/prompt").and_then(Value::as_str).and_then(user_text).into_iter().collect()
        }
        _ => Vec::new(),
    };
    let at = v.get("timestamp").and_then(Value::as_str);
    // toolUseResult は行ごとに 1 つで、その行の tool_result（1 つだけ）の詳しい結果
    let detail = v.get("toolUseResult").filter(|t| t.is_object());
    let prompt = is_prompt(v).then(|| uuid(v)).flatten();
    for e in &mut entries {
        e.at = at.map(String::from);
        if e.kind == Kind::User {
            e.uuid = prompt.map(String::from);
        }
        if let (Kind::Result, Some(d)) = (&e.kind, detail) {
            (e.outcome, e.change) = outcome_of(d);
        }
    }
    entries
}

/// Claude Code の toolUseResult から、結果の短い要約と、ファイルの変更を作る。
/// ツールの名前は結果の行に無いので、項目の形で見分ける（どれも公開された仕様ではない）
fn outcome_of(d: &Value) -> (Option<String>, Option<Change>) {
    let num = |k: &str| d.get(k).and_then(Value::as_u64);
    let text = |k: &str| d.get(k).and_then(Value::as_str);
    if d.get("backgroundTaskId").is_some() || d.get("isAsync").and_then(Value::as_bool) == Some(true) {
        return (Some("裏で実行".into()), None);
    }
    if let Some(lines) = d.pointer("/file/numLines").and_then(Value::as_u64) {
        return (Some(format!("{lines} 行")), None);
    }
    if let Some(path) = text("filePath") {
        let (mut added, mut removed) = (0, 0);
        let mut diff: Vec<String> = Vec::new();
        for hunk in d.get("structuredPatch").and_then(Value::as_array).into_iter().flatten() {
            let n = |k: &str| hunk.get(k).and_then(Value::as_u64).unwrap_or(0);
            diff.push(format!("@@ -{},{} +{},{} @@", n("oldStart"), n("oldLines"), n("newStart"), n("newLines")));
            for l in hunk.get("lines").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                match l.as_bytes().first() {
                    Some(b'+') => added += 1,
                    Some(b'-') => removed += 1,
                    _ => {}
                }
                diff.push(l.to_string());
            }
        }
        // 新しく作ったファイルは差分が空で、中身がすべて増えた行になる
        if text("type") == Some("create") {
            let content = text("content").unwrap_or("");
            added = content.lines().count();
            diff = std::iter::once(format!("@@ -0,0 +1,{added} @@")).chain(content.lines().map(|l| format!("+{l}"))).collect();
        }
        if diff.len() > MAX_DIFF_LINES {
            diff.truncate(MAX_DIFF_LINES);
            diff.push(" …（長いので、ここから先は省きました）".into());
        }
        let change = Change { path: path.to_string(), added, removed, diff: diff.join("\n") };
        return (Some(format!("+{added} −{removed}")), Some(change));
    }
    if let Some(files) = num("numFiles") {
        let n = if text("mode") == Some("content") { num("numLines").unwrap_or(files) } else { files };
        return (Some(format!("{n} 件")), None);
    }
    if let Some(ms) = num("totalDurationMs") {
        return (Some(format!("{}秒", ms / 1000)), None);
    }
    if d.get("stdout").is_some() {
        if d.get("interrupted").and_then(Value::as_bool) == Some(true) {
            return (Some("中断".into()), None);
        }
        let lines = text("stdout").map_or(0, |s| s.lines().count());
        return (Some(if lines == 0 { "完了".into() } else { format!("出力 {lines} 行") }), None);
    }
    (None, None)
}

/// Codex の記録（~/.codex/sessions/…/rollout-*.jsonl）の行。会話そのものは response_item に入っていて、
/// event_msg は同じ内容の通知なので読まない
fn codex_entries(p: &Value) -> Vec<Entry> {
    let text_of = |p: &Value| -> String {
        p.get("content")
            .and_then(Value::as_array)
            .map(|parts| parts.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    };
    let call_id = |p: &Value| p.get("call_id").and_then(Value::as_str).map(String::from);
    match p.get("type").and_then(Value::as_str) {
        Some("message") => match p.get("role").and_then(Value::as_str) {
            // 先頭に差し込まれる AGENTS.md と <environment_context> は人の発言ではない
            Some("user") => {
                let text = text_of(p);
                if text.trim_start().starts_with("# AGENTS.md instructions") {
                    return Vec::new();
                }
                user_text(&text).into_iter().collect()
            }
            Some("assistant") => {
                let text = text_of(p);
                let text = text.trim();
                if text.is_empty() { Vec::new() } else { vec![entry(Kind::Assistant, truncate(text, MAX_TEXT))] }
            }
            _ => Vec::new(),
        },
        Some(kind @ ("function_call" | "custom_tool_call")) => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let raw = p.get(if kind == "function_call" { "arguments" } else { "input" }).and_then(Value::as_str).unwrap_or("");
            let text = match serde_json::from_str::<Value>(raw) {
                Ok(v @ Value::Object(_)) => tool_summary(&v),
                _ => truncate(raw.trim(), MAX_TOOL_INPUT),
            };
            vec![Entry { kind: Kind::Tool, text, tool: Some(name), id: call_id(p), error: false, images: Vec::new(), at: None, outcome: None, change: None, todo: None, uuid: None }]
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let text = match p.get("output") {
                // 古い版は {"output": …, "metadata": …} を文字列にして入れていた
                Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
                    Ok(Value::Object(o)) => o.get("output").and_then(Value::as_str).unwrap_or(s).to_string(),
                    _ => s.clone(),
                },
                Some(v) => v.get("content").and_then(Value::as_str).map(String::from).unwrap_or_else(|| v.to_string()),
                None => String::new(),
            };
            vec![Entry { kind: Kind::Result, text: truncate(text.trim(), MAX_RESULT), tool: None, id: call_id(p), error: false, images: Vec::new(), at: None, outcome: None, change: None, todo: None, uuid: None }]
        }
        _ => Vec::new(),
    }
}

/// Copilot CLI の記録の行（type と data の組）。ツールの開始（tool.execution_start）は呼び出しと同じ内容なので読まず、
/// 呼び出しは assistant.message の toolRequests から、結果は tool.execution_complete から作る
fn copilot_entries(t: &str, d: &Value) -> Vec<Entry> {
    let text = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or("");
    let call_id = |v: &Value| v.get("toolCallId").and_then(Value::as_str).map(String::from);
    match t {
        "user.message" => user_text(text("content")).into_iter().collect(),
        "assistant.message" => {
            let reply = text("content").trim();
            let mut out: Vec<Entry> = Vec::new();
            if !reply.is_empty() {
                out.push(entry(Kind::Assistant, truncate(reply, MAX_TEXT)));
            }
            for call in d.get("toolRequests").and_then(Value::as_array).into_iter().flatten() {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let input = call.get("arguments").unwrap_or(&Value::Null);
                out.push(Entry { tool: Some(name), id: call_id(call), ..entry(Kind::Tool, tool_summary(input)) });
            }
            out
        }
        "tool.execution_complete" => {
            let raw = d.pointer("/result/content").and_then(Value::as_str).unwrap_or("");
            // シェルの結果の末尾には「<shellId: 0 completed with exit code 0>」が付く
            let body: Vec<&str> = raw.lines().filter(|l| !l.starts_with("<shellId:")).collect();
            let outcome = d.pointer("/shellExecution/exitCode").and_then(Value::as_i64).map(|code| match (code, body.len()) {
                (0, 0) => "完了".to_string(),
                (0, n) => format!("出力 {n} 行"),
                (c, _) => format!("終了コード {c}"),
            });
            let success = d.get("success").and_then(Value::as_bool).unwrap_or(true);
            vec![Entry { id: call_id(d), error: !success, outcome, ..entry(Kind::Result, truncate(body.join("\n").trim(), MAX_RESULT)) }]
        }
        _ => Vec::new(),
    }
}

/// Antigravity CLI の記録の行（1 行が 1 ステップ）。ツールの呼び出しにも結果にも ID が無く、
/// 結果は呼び出しの次のステップから呼んだ順に入るので、結果のステップ番号を ID にして結び付ける
fn antigravity_entries(v: &Value) -> Vec<Entry> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let step = v.get("step_index").and_then(Value::as_u64).unwrap_or(0);
    match text("type") {
        "USER_INPUT" => {
            let content = text("content");
            let request = between(content, "<USER_REQUEST>", "</USER_REQUEST>").unwrap_or(content);
            user_text(request.trim()).into_iter().collect()
        }
        "PLANNER_RESPONSE" => {
            let reply = text("content").trim();
            let mut out: Vec<Entry> = Vec::new();
            if !reply.is_empty() {
                out.push(entry(Kind::Assistant, truncate(reply, MAX_TEXT)));
            }
            for (i, call) in v.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
                let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                // 1.5.0 までは引数の値を JSON の文字列にして入れていた（"\"echo hi\""）
                let args: serde_json::Map<String, Value> = call
                    .get("args")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .map(|(k, a)| match a.as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()) {
                        Some(inner @ Value::String(_)) => (k.clone(), inner),
                        _ => (k.clone(), a.clone()),
                    })
                    .collect();
                let id = format!("agy-{}", step + 1 + i as u64);
                out.push(Entry { tool: Some(name), id: Some(id), ..entry(Kind::Tool, tool_summary(&Value::Object(args))) });
            }
            out
        }
        "GENERIC" => {
            let failed = text("status") == "ERROR";
            let body = if failed && !text("error").is_empty() {
                text("error").to_string()
            } else {
                // 結果の前に「Created At: …」「Completed At: …」の行が付く
                text("content").lines().filter(|l| !l.starts_with("Created At:") && !l.starts_with("Completed At:")).collect::<Vec<_>>().join("\n")
            };
            vec![Entry { id: Some(format!("agy-{step}")), error: failed, ..entry(Kind::Result, truncate(body.trim(), MAX_RESULT)) }]
        }
        _ => Vec::new(),
    }
}

/// 「/名前」で打ったスキルは、記録ではほかのスラッシュコマンドと同じ形で残り、続けて Claude Code がスキルの中身を
/// 「Base directory for this skill: <フォルダ>」で始まる isMeta の行として差し込む。この行で、前のコマンドがスキルだと分かる。
/// エージェントが Skill ツールで呼んだときも同じ行が入るが、sourceToolUseID が付き、ツールの行で分かるので出さない
fn typed_skill(v: &Value) -> Option<Entry> {
    const PREFIX: &str = "Base directory for this skill:";
    if v.get("sourceToolUseID").is_some() {
        return None;
    }
    let text = match v.pointer("/message/content")? {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => blocks.first()?.get("text")?.as_str()?,
        _ => return None,
    };
    let dir = text.strip_prefix(PREFIX)?.lines().next()?.trim();
    let name = dir.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().filter(|n| !n.is_empty())?;
    Some(Entry { tool: Some("Skill".into()), ..entry(Kind::Command, name.to_string()) })
}

fn entry(kind: Kind, text: String) -> Entry {
    Entry { kind, text, tool: None, id: None, error: false, images: Vec::new(), at: None, outcome: None, change: None, todo: None, uuid: None }
}

/// 人が打った発言。スラッシュコマンドは名前だけにし、Claude Code が差し込むタグ付きの文は出さない
fn user_text(s: &str) -> Option<Entry> {
    // 「!」で始めたシェルのコマンドは、打ったものが <bash-input>、出力が <bash-stdout> と <bash-stderr> で残る（Claude Code）
    if let Some(cmd) = between(s, "<bash-input>", "</bash-input>") {
        return Some(entry(Kind::Command, format!("! {}", cmd.trim())));
    }
    if s.trim_start().starts_with("<bash-stdout>") || s.trim_start().starts_with("<bash-stderr>") {
        let out = between(s, "<bash-stdout>", "</bash-stdout>").unwrap_or("").trim();
        let err = between(s, "<bash-stderr>", "</bash-stderr>").unwrap_or("").trim();
        let text = [out, err].into_iter().filter(|t| !t.is_empty()).collect::<Vec<_>>().join("
");
        return Some(Entry { error: out.is_empty() && !err.is_empty(), ..entry(Kind::Result, truncate(&text, MAX_RESULT)) });
    }
    if let Some(name) = between(s, "<command-name>", "</command-name>") {
        let args = between(s, "<command-args>", "</command-args>").unwrap_or("").trim();
        let text = if args.is_empty() { name.to_string() } else { format!("{name} {args}") };
        return Some(entry(Kind::Command, text));
    }
    let s = without_paste_tags(s);
    let s = s.trim();
    // Esc で止めると、Claude Code は「[Request interrupted by user]」「[Request interrupted by user for tool use]」を
    // 人の発言として記録に書く。打ったものではないので、区切りとして出す
    if s.starts_with("[Request interrupted by user") && s.ends_with(']') {
        return Some(entry(Kind::Command, "中断しました".into()));
    }
    (!s.is_empty() && !s.starts_with('<')).then(|| entry(Kind::User, truncate(s, MAX_TEXT)))
}

/// Claude Code は、貼り付けた文章を記録では `<pasted_content id="…">` と `</pasted_content id="…">` の行で囲む。
/// エージェントに渡す目印で、利用者が書いたものではないので、表示では囲みの行だけを取り除く
fn without_paste_tags(s: &str) -> String {
    let is_tag = |l: &str| {
        let l = l.trim();
        l.len() < 64 && (l.starts_with("<pasted_content") || l.starts_with("</pasted_content")) && l.ends_with('>')
    };
    s.lines().filter(|l| !is_tag(l)).collect::<Vec<_>>().join("\n")
}

/// 画像のブロック（`{"type":"image","source":{"type":"base64",…}}`）を、表示にそのまま使える data URL にする。
/// 表示に使うのは img 要素だけだが、SVG は避けて写真・スクリーンショットの形式に限る
fn image_url(b: &Value) -> Result<String, &'static str> {
    let source = b.get("source").ok_or("[画像]")?;
    let media = source.get("media_type").and_then(Value::as_str).unwrap_or("");
    let data = source.get("data").and_then(Value::as_str).filter(|_| source.get("type").and_then(Value::as_str) == Some("base64"));
    match data {
        Some(_) if !IMAGE_TYPES.contains(&media) => Err("[画像]"),
        Some(d) if d.len() > MAX_IMAGE => Err("[画像（大きいので表示しません）]"),
        Some(d) if d.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=')) => Ok(format!("data:{media};base64,{d}")),
        _ => Err("[画像]"),
    }
}

fn user_block(b: &Value) -> Option<Entry> {
    match b.get("type")?.as_str()? {
        "text" => user_text(b.get("text")?.as_str()?),
        "image" => Some(match image_url(b) {
            Ok(url) => Entry { images: vec![url], ..entry(Kind::User, String::new()) },
            Err(text) => entry(Kind::User, text.into()),
        }),
        "tool_result" => {
            let mut images = Vec::new();
            let text = match b.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => parts
                    .iter()
                    .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                        Some("image") => match image_url(p) {
                            Ok(url) => {
                                images.push(url);
                                None
                            }
                            Err(text) => Some(text),
                        },
                        _ => p.get("text").and_then(Value::as_str),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            let error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let id = b.get("tool_use_id").and_then(Value::as_str).map(String::from);
            Some(Entry { kind: Kind::Result, text: truncate(text.trim(), MAX_RESULT), tool: None, id, error, images, at: None, outcome: None, change: None, todo: None, uuid: None })
        }
        _ => None,
    }
}

/// 貼り付けた画像は、発言の文と別のブロックで記録されるので、同じ発言の吹き出しにまとめる
fn merge_user_images(entries: Vec<Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::with_capacity(entries.len());
    for e in entries {
        if let (Kind::User, true, Some(prev)) = (&e.kind, e.text.is_empty(), out.last_mut()) {
            if prev.kind == Kind::User {
                prev.images.extend(e.images);
                continue;
            }
        }
        out.push(e);
    }
    out
}

/// 予定を書くツール。古い版は TodoWrite で一覧ごと、今の版は TaskCreate / TaskUpdate で 1 件ずつ書く
const TODO_TOOLS: &[&str] = &["TodoWrite", "TaskCreate", "TaskUpdate"];

fn assistant_block(b: &Value) -> Option<Entry> {
    match b.get("type")?.as_str()? {
        "text" => {
            let s = b.get("text")?.as_str()?.trim();
            (!s.is_empty()).then(|| entry(Kind::Assistant, truncate(s, MAX_TEXT)))
        }
        // Claude Code は思考そのものを空で記録し、利用者向けに書いた途中経過だけを thinking に入れて、
        // ターミナルでは「· summary」を添えた返事として出す。中身があるものだけ返事として出す
        "thinking" => {
            let s = b.get("thinking")?.as_str()?.trim();
            (!s.is_empty()).then(|| entry(Kind::Assistant, truncate(s, MAX_TEXT)))
        }
        "tool_use" => {
            let name = b.get("name")?.as_str()?.to_string();
            let text = tool_summary(b.get("input").unwrap_or(&Value::Null));
            let id = b.get("id").and_then(Value::as_str).map(String::from);
            let todo = TODO_TOOLS.contains(&name.as_str()).then(|| b.get("input").cloned()).flatten();
            Some(Entry { kind: Kind::Tool, text, tool: Some(name), id, error: false, images: Vec::new(), at: None, outcome: None, change: None, todo, uuid: None })
        }
        _ => None,
    }
}

/// ツールの入力のうち、何をしようとしているかが一番わかる 1 項目
fn tool_summary(input: &Value) -> String {
    // 質問（AskUserQuestion）は、入力の JSON ではなく最初の問いの文を出す
    if let Some(q) = input.pointer("/questions/0/question").and_then(Value::as_str) {
        return truncate(q.trim(), MAX_TOOL_INPUT);
    }
    // 大文字で始まるものは Antigravity CLI の引数
    const KEYS: &[&str] = &[
        "command", "cmd", "file_path", "path", "pattern", "url", "query", "description", "prompt", "skill", "CommandLine", "Path", "AbsolutePath", "TargetFile", "Query", "Url",
    ];
    let text = KEYS
        .iter()
        .find_map(|k| match input.get(*k)? {
            Value::String(s) => Some(s.clone()),
            // Codex の shell は ["powershell", "-Command", "…"] のように配列で渡す
            Value::Array(parts) => parts.last().and_then(Value::as_str).map(String::from),
            _ => None,
        })
        .unwrap_or_else(|| if input.is_null() { String::new() } else { input.to_string() });
    truncate(text.trim(), MAX_TOOL_INPUT)
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = s.find(open)? + open.len();
    let len = s[start..].find(close)?;
    Some(&s[start..start + len])
}

fn truncate(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn kinds(v: Value) -> Vec<(Kind, String)> {
        entries_of(&v).into_iter().map(|e| (e.kind, e.text)).collect()
    }

    #[test]
    fn hook_path_must_be_absolute_jsonl() {
        assert!(path_from_hook(r#"{"transcript_path":"C:\\Users\\a\\.claude\\projects\\x\\s.jsonl"}"#).is_some());
        assert!(path_from_hook(r#"{"transcript_path":"relative.jsonl"}"#).is_none());
        assert!(path_from_hook(r#"{"transcript_path":"C:\\Windows\\win.ini"}"#).is_none());
        assert!(path_from_hook("not json").is_none());
    }

    #[test]
    fn tool_outcomes() {
        let o = |d: Value| outcome_of(&d);
        assert_eq!(o(json!({"type":"text","file":{"filePath":"a.css","numLines":42}})).0.as_deref(), Some("42 行"));
        let edit = o(json!({"filePath":"src/a.css","structuredPatch":[{"oldStart":4,"oldLines":2,"newStart":4,"newLines":3,"lines":[" x","-old","+new","+more"]}]}));
        let diff = "@@ -4,2 +4,3 @@\n x\n-old\n+new\n+more".to_string();
        assert_eq!(edit, (Some("+2 −1".into()), Some(Change { path: "src/a.css".into(), added: 2, removed: 1, diff })));
        let create = o(json!({"type":"create","filePath":"b.ts","content":"1\n2\n3\n","structuredPatch":[]}));
        assert_eq!(create.1.map(|c| (c.added, c.removed, c.diff)), Some((3, 0, "@@ -0,0 +1,3 @@\n+1\n+2\n+3".to_string())));
        assert_eq!(o(json!({"mode":"files_with_matches","numFiles":3,"filenames":[]})).0.as_deref(), Some("3 件"));
        assert_eq!(o(json!({"mode":"content","numFiles":0,"numLines":7})).0.as_deref(), Some("7 件"));
        assert_eq!(o(json!({"stdout":"ok\nok\n","stderr":"","interrupted":false})).0.as_deref(), Some("出力 2 行"));
        assert_eq!(o(json!({"stdout":"","stderr":"","backgroundTaskId":"b1"})).0.as_deref(), Some("裏で実行"));
        assert_eq!(o(json!({"skill":"x"})), (None, None));

        let line = json!({"type":"user","timestamp":"2026-10-29T01:00:00Z","toolUseResult":{"file":{"numLines":5}},
            "message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"…"}]}});
        let e = entries_of(&line);
        assert_eq!((e[0].outcome.as_deref(), e[0].at.as_deref()), (Some("5 行"), Some("2026-10-29T01:00:00Z")));
    }

    #[test]
    fn images_in_messages_and_results() {
        let img = |media: &str, data: &str| json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}});
        let v = json!({"type":"user","message":{"content":[{"type":"text","text":"スクショ\n[Image #1]"}, img("image/png", "iVBORw0K"), img("image/svg+xml", "PHN2Zz4=")]}});
        let e = entries_of(&v);
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].text.as_str(), e[0].images.as_slice()), ("スクショ\n[Image #1]", &["data:image/png;base64,iVBORw0K".to_string()][..]));
        // SVG は出さず、文字で置き換える
        assert_eq!((e[1].text.as_str(), e[1].images.len()), ("[画像]", 0));

        let r = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[img("image/jpeg", "/9j/4AAQ"), img("image/png", "bad\"data")]}]}});
        let e = entries_of(&r);
        assert_eq!((e[0].text.as_str(), e[0].images.as_slice()), ("[画像]", &["data:image/jpeg;base64,/9j/4AAQ".to_string()][..]));
    }

    #[test]
    fn user_messages() {
        let cmd = "<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>opus</command-args>";
        assert_eq!(kinds(json!({"type":"user","message":{"content":cmd}})), vec![(Kind::Command, "/model opus".into())]);
        assert_eq!(kinds(json!({"type":"user","message":{"content":"直して"}})), vec![(Kind::User, "直して".into())]);
        assert!(kinds(json!({"type":"user","message":{"content":"<local-command-stdout></local-command-stdout>"}})).is_empty());
        // 「!」で実行したシェルのコマンドと、その出力
        assert_eq!(kinds(json!({"type":"user","message":{"content":"<bash-input> npm test</bash-input>"}})), vec![(Kind::Command, "! npm test".into())]);
        let out = entries_of(&json!({"type":"user","message":{"content":"<bash-stdout>ok</bash-stdout><bash-stderr></bash-stderr>"}}));
        assert_eq!((&out[0].kind, out[0].text.as_str(), out[0].error), (&Kind::Result, "ok", false));
        let err = entries_of(&json!({"type":"user","message":{"content":"<bash-stdout></bash-stdout><bash-stderr>not found</bash-stderr>"}}));
        assert_eq!((err[0].text.as_str(), err[0].error), ("not found", true));
        let interrupted = json!({"type":"user","message":{"content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}});
        assert_eq!(kinds(interrupted), vec![(Kind::Command, "中断しました".into())]);
        assert!(kinds(json!({"type":"user","isMeta":true,"message":{"content":"meta"}})).is_empty());
        // 打ったスキルの中身の行は、スキルの名前だけにする。Skill ツールで呼んだもの（sourceToolUseID 付き）は出さない
        let skill = |src: Option<&str>| {
            let mut v = json!({"type":"user","isMeta":true,"message":{"content":[{"type":"text","text":"Base directory for this skill: C:\\Users\\a\\.claude\\skills\\handoff\n\nWrite a handoff"}]}});
            if let Some(s) = src {
                v["sourceToolUseID"] = json!(s);
            }
            entries_of(&v)
        };
        let typed = skill(None);
        assert_eq!((typed.len(), typed[0].text.as_str(), typed[0].tool.as_deref()), (1, "handoff", Some("Skill")));
        assert!(skill(Some("toolu_1")).is_empty());
        // 作業中に送って区切りで渡された指示は出し、裏のシェルの知らせは出さない
        let queued = |prompt: &str, kind: &str| json!({"type":"attachment","attachment":{"type":"queued_command","prompt":prompt,"commandMode":"prompt","origin":{"kind":kind}}});
        assert_eq!(kinds(queued("こっちも直して", "human")), vec![(Kind::User, "こっちも直して".into())]);
        assert!(kinds(queued("<task-notification>x</task-notification>", "task-notification")).is_empty());
        // compact の要約は自分の発言として出さず、区切りにする
        let summary = json!({"type":"user","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"content":"This session is being continued from a previous conversation..."}});
        assert_eq!(kinds(summary), vec![(Kind::Command, "会話を要約して続けています（compact）".into())]);

        // 貼り付けの囲みの行は出さない。貼り付けだけの発言も、囲みで始まるからといって消さない
        let pasted = "\n\n<pasted_content id=\"2225\">\n# 依頼\n直して\n</pasted_content id=\"2225\">\n";
        assert_eq!(kinds(json!({"type":"user","message":{"content":pasted}})), vec![(Kind::User, "# 依頼\n直して".into())]);
        let mixed = "これを見て\n<pasted_content id=\"ab12\">\nerror: x\n</pasted_content id=\"ab12\">";
        assert_eq!(kinds(json!({"type":"user","message":{"content":mixed}})), vec![(Kind::User, "これを見て\nerror: x".into())]);
    }

    #[test]
    fn subagent_transcripts() {
        let dir = std::env::temp_dir().join(format!("tower-subagents-{}", std::process::id()));
        let sub = dir.join("s").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let main = dir.join("s.jsonl");
        let line = |t: &str, side: bool| format!("{}\n", json!({"type":"user","isSidechain":side,"message":{"content":t}}));
        std::fs::write(&main, format!("{}{}", line("本体", false), line("古い版のサブ", true))).unwrap();
        std::fs::write(sub.join("agent-a1.jsonl"), line("調べて", true)).unwrap();
        std::fs::write(sub.join("agent-a1.meta.json"), r#"{"description":"調査","agentType":"Explore","toolUseId":"toolu_1"}"#).unwrap();
        std::fs::write(sub.join("agent-bad id.jsonl"), "").unwrap();

        let texts = |c: Chunk| c.entries.into_iter().map(|e| e.text).collect::<Vec<_>>();
        assert_eq!(texts(read(Some(main.clone()), None, 0, None, false, None, None).unwrap()), ["本体"]);
        let list = subagents(&main);
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].id.as_str(), list[0].description.as_str(), list[0].tool_use_id.as_deref()), ("a1", "調査", Some("toolu_1")));
        let path = subagent_path(&main, "a1").unwrap();
        assert_eq!(texts(read(Some(path), None, 0, None, true, None, None).unwrap()), ["調べて"]);
        assert!(subagent_path(&main, "../s").is_err());
        assert!(subagent_path(&main, "").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn subagents_running_from_the_main_transcript() {
        let dir = std::env::temp_dir().join(format!("tower-agent-state-{}", std::process::id()));
        let sub = dir.join("s").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let main = dir.join("s.jsonl");
        let call = |ids: &[&str]| json!({"type":"assistant","message":{"content":ids.iter().map(|id| json!({"type":"tool_use","id":id,"name":"Agent","input":{}})).collect::<Vec<_>>()}});
        let result = |tool: &str, r: Value| json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":tool,"content":"x"}]},"toolUseResult":r});
        let done = |task: &str| json!({"type":"queue-operation","operation":"enqueue","content":format!("<task-notification>\n<task-id>{task}</task-id>\n<status>completed</status>\n</task-notification>")});
        let lines = |vs: &[Value]| vs.iter().map(|v| format!("{v}\n")).collect::<String>();
        for (agent, tool) in [("a1", "t1"), ("a2", "t2"), ("a3", "t3"), ("a4", "t4")] {
            std::fs::write(sub.join(format!("agent-{agent}.jsonl")), "").unwrap();
            std::fs::write(sub.join(format!("agent-{agent}.meta.json")), json!({"toolUseId": tool}).to_string()).unwrap();
        }
        // a1: 呼び出しの結果がまだ無い、a2・a3: 裏で動かした、a4: 結果が届いた
        std::fs::write(
            &main,
            lines(&[
                call(&["t1", "t2", "t3", "t4"]),
                result("t2", json!({"isAsync":true,"status":"async_launched","agentId":"a2"})),
                result("t3", json!({"isAsync":true,"status":"async_launched","agentId":"a3"})),
                result("t4", json!({"status":"completed","agentId":"a4"})),
            ]),
        )
        .unwrap();
        let states = || {
            let mut v: Vec<_> = subagents(&main).into_iter().map(|a| (a.id, a.running)).collect();
            v.sort();
            v
        };
        let s = |id: &str, r: Option<bool>| (id.to_string(), r);
        assert_eq!(states(), [s("a1", Some(true)), s("a2", Some(true)), s("a3", Some(true)), s("a4", Some(false))]);
        // 終わった知らせと、meta.json の finished
        std::fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(lines(&[done("a2")]).as_bytes()).unwrap();
        std::fs::write(sub.join("agent-a3.meta.json"), json!({"toolUseId": "t3", "finished": true}).to_string()).unwrap();
        assert_eq!(states(), [s("a1", Some(true)), s("a2", Some(false)), s("a3", Some(false)), s("a4", Some(false))]);

        // スキルの中で動かしたもの（本体の記録に呼び出しが無い）は、自分の記録の終わりで見る。
        // a5 はツールの結果を待っている、a6 は返事を書き終えた
        let waits = json!({"type":"assistant","isSidechain":true,"message":{"content":[{"type":"tool_use","id":"x","name":"Bash","input":{}}],"stop_reason":"tool_use"}});
        let ends = json!({"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"終わり"}],"stop_reason":"end_turn"}});
        for (agent, last) in [("a5", &waits), ("a6", &ends)] {
            std::fs::write(sub.join(format!("agent-{agent}.jsonl")), lines(std::slice::from_ref(last))).unwrap();
            std::fs::write(sub.join(format!("agent-{agent}.meta.json")), json!({"description": "/code-review"}).to_string()).unwrap();
        }
        let v = states();
        assert_eq!(&v[4..], [s("a5", Some(true)), s("a6", Some(false))]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn subagent_tail_tells_whether_it_still_works() {
        let dir = std::env::temp_dir().join(format!("tower-agent-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.jsonl");
        let check = |vs: &[Value]| {
            std::fs::write(&f, vs.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();
            working(&f)
        };
        let say = |content: Value| json!({"type":"assistant","message":{"content":content}});
        assert_eq!(check(&[say(json!([{"type":"text","text":"done"}]))]), Some(false));
        assert_eq!(check(&[say(json!([{"type":"tool_use","id":"t","name":"Read","input":{}}]))]), Some(true));
        // 結果や続きの指示を受け取って、次を考えている
        assert_eq!(check(&[say(json!([{"type":"text","text":"done"}])), json!({"type":"user","message":{"content":"続けて"}})]), Some(true));
        // 最後の行が会話でないもの（要約の題名など）は飛ばす
        assert_eq!(check(&[say(json!([{"type":"text","text":"done"}])), json!({"type":"ai-title","aiTitle":"x"})]), Some(false));
        assert_eq!(check(&[]), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_shells() {
        let dir = std::env::temp_dir().join(format!("tower-shells-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("tasks")).unwrap();
        let main = dir.join("s.jsonl");
        let out = |id: &str| dir.join("tasks").join(format!("{id}.output"));
        std::fs::write(out("b1"), "building\n[exited with code 0]\n").unwrap();
        let call = |id: &str, desc: &str| json!({"type":"assistant","timestamp":"2026-10-28T01:00:00Z","message":{"content":[
            {"type":"tool_use","id":id,"name":"Bash","input":{"command":"npm run build","description":desc,"run_in_background":true}}]}});
        let began = |tool: &str, task: &str| json!({"type":"user","timestamp":"2026-10-28T01:00:01Z","message":{"content":[
            {"type":"tool_result","tool_use_id":tool,"content":format!("Command running in background with ID: {task}. Output is being written to: {}. You will be notified.", out(task).display())}]},
            "toolUseResult":{"backgroundTaskId":task}});
        let done = |task: &str, status: &str| json!({"type":"attachment","attachment":{"type":"queued_command",
            "prompt":format!("<task-notification>\n<task-id>{task}</task-id>\n<status>{status}</status>\n</task-notification>")}});
        let lines = |vs: &[Value]| vs.iter().map(|v| format!("{v}\n")).collect::<String>();
        // ツールの結果に紛れた知らせの文字列は拾わない
        let grep = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"<task-notification><task-id>b2</task-id><status>failed</status>"}]}});
        std::fs::write(&main, lines(&[call("t1", "ビルド"), began("t1", "b1"), call("t2", "サーバー"), began("t2", "b2"), grep])).unwrap();

        let list = shells(&main);
        assert_eq!(list.iter().map(|s| (s.id.as_str(), s.status.as_str())).collect::<Vec<_>>(), [("b2", "running"), ("b1", "running")]);
        assert_eq!((list[1].description.as_str(), list[1].command.as_str()), ("ビルド", "npm run build"));

        // TaskStop で止めたものは、終わった知らせが無くても止まったとみなす
        let stop = |task: &str| json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t9","content":"{}"}]},
            "toolUseResult":{"message":format!("Successfully stopped task: {task} (npm run dev)"),"task_id":task,"task_type":"local_bash"}});
        std::fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(lines(&[done("b1", "completed"), stop("b2")]).as_bytes()).unwrap();
        assert_eq!(shells(&main).iter().map(|s| s.status.as_str()).collect::<Vec<_>>(), ["killed", "completed"]);
        assert_eq!(shell_output(&main, "b1").unwrap().text, "building\n[exited with code 0]\n");
        assert!(shell_output(&main, "zz").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn assistant_and_tools() {
        let v = json!({"type":"assistant","message":{"content":[
            {"type":"thinking","thinking":""},
            {"type":"thinking","thinking":"設定を確認します。

"},
            {"type":"text","text":"見ます"},
            {"type":"tool_use","name":"Bash","input":{"command":"ls","description":"一覧"}}
        ]}});
        let e = entries_of(&v);
        assert_eq!(e.len(), 3);
        assert_eq!((&e[0].kind, e[0].text.as_str()), (&Kind::Assistant, "設定を確認します。"));
        assert_eq!((&e[2].kind, e[2].tool.as_deref(), e[2].text.as_str()), (&Kind::Tool, Some("Bash"), "ls"));
        let r = json!({"type":"user","message":{"content":[{"type":"tool_result","content":[{"type":"text","text":"err"}],"is_error":true}]}});
        let e = entries_of(&r);
        assert!(e[0].error && e[0].kind == Kind::Result && e[0].text == "err");
    }

    #[test]
    fn reads_only_complete_lines_and_resumes() {
        let dir = std::env::temp_dir().join(format!("tower-transcript-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let line = |t: &str| format!("{}\n", json!({"type":"user","message":{"content":t}}));
        std::fs::write(&path, format!("{}{}", line("一"), r#"{"type":"user","mess"#)).unwrap();
        let first = read(Some(path.clone()), None, 0, None, false, None, None).unwrap();
        assert!(first.reset);
        assert_eq!(first.entries.len(), 1);

        std::fs::write(&path, format!("{}{}", line("一"), line("二"))).unwrap();
        let next = read(Some(path.clone()), first.path.clone(), first.offset, None, false, None, None).unwrap();
        assert!(!next.reset);
        assert_eq!(next.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), vec!["二"]);

        let other = read(Some(path.clone()), Some("other.jsonl".into()), next.offset, Some(1), false, None, None).unwrap();
        assert!(other.reset);
        assert_eq!(other.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), vec!["二"]);
        // limit で古いものを捨てたら、前の会話があることを知らせる
        assert!(other.more && other.start == 0);
        assert!(!first.more);

        // 前の会話を読み足すときは、渡した位置の次の行の頭から読み直す
        std::fs::write(&path, format!("{}{}{}", line("一"), line("二"), line("三"))).unwrap();
        let from_mid = read(Some(path.clone()), first.path.clone(), next.offset, None, false, Some(3), None).unwrap();
        assert!(from_mid.reset && from_mid.more);
        assert_eq!(from_mid.start, line("一").len() as u64);
        assert_eq!(from_mid.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(), vec!["二", "三"]);
        let all = read(Some(path.clone()), first.path.clone(), next.offset, None, false, Some(0), None).unwrap();
        assert!(!all.more);
        assert_eq!(all.entries.len(), 3);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn todo_tools_keep_their_input() {
        let v = json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"t1","name":"TaskCreate","input":{"subject":"テストを書く","description":"…"}},
            {"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"a.ts"}}
        ]}});
        let e = entries_of(&v);
        assert_eq!(e[0].todo, Some(json!({"subject":"テストを書く","description":"…"})));
        assert_eq!(e[1].todo, None);
    }

    #[test]
    fn follows_the_current_branch_after_rewind() {
        let dir = std::env::temp_dir().join(format!("tower-branch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let user = |id: &str, parent: Option<&str>, t: &str| json!({"type":"user","uuid":id,"parentUuid":parent,"message":{"content":t}});
        let say = |id: &str, parent: &str, t: &str| json!({"type":"assistant","uuid":id,"parentUuid":parent,"message":{"content":[{"type":"text","text":t}]}});
        let call = |id: &str, parent: &str, tool: &str| json!({"type":"assistant","uuid":id,"parentUuid":parent,"message":{"content":[{"type":"tool_use","id":tool,"name":"Read","input":{"file_path":tool}}]}});
        let result = |id: &str, parent: &str, tool: &str| json!({"type":"user","uuid":id,"parentUuid":parent,"message":{"content":[{"type":"tool_result","tool_use_id":tool,"content":"ok"}]}});
        let lines = |vs: &[Value]| vs.iter().map(|v| format!("{v}\n")).collect::<String>();
        // 並列に呼んだツールの結果（r1 は c1 を親にする）も残す
        let first = [user("u1", None, "一つ目"), call("c1", "u1", "a"), call("c2", "c1", "b"), result("r1", "c1", "a"), result("r2", "c2", "b"), say("a1", "r2", "はい1"),
            user("u2", Some("a1"), "二つ目"), say("a2", "u2", "はい2")];
        std::fs::write(&path, lines(&first)).unwrap();
        let texts = |c: &Chunk| c.entries.iter().filter(|e| matches!(e.kind, Kind::User | Kind::Assistant)).map(|e| e.text.clone()).collect::<Vec<_>>();
        let a = read(Some(path.clone()), None, 0, None, false, None, None).unwrap();
        assert_eq!(texts(&a), ["一つ目", "はい1", "二つ目", "はい2"]);
        assert_eq!(a.entries.iter().filter(|e| e.kind == Kind::Result).count(), 2);
        assert_eq!(a.tip.as_deref(), Some("a2"));

        // 「二つ目」を巻き戻して、「はい1」の次に書き直した
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(lines(&[user("u3", Some("a1"), "二つ目（直した）"), say("a3", "u3", "はい3")]).as_bytes()).unwrap();
        let b = read(Some(path.clone()), a.path.clone(), a.offset, None, false, None, a.tip.clone()).unwrap();
        assert!(b.reset);
        assert_eq!(texts(&b), ["一つ目", "はい1", "二つ目（直した）", "はい3"]);

        // ふつうに続けたときは読み直さない
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(lines(&[user("u4", Some("a3"), "三つ目")]).as_bytes()).unwrap();
        let c = read(Some(path.clone()), b.path.clone(), b.offset, None, false, None, b.tip.clone()).unwrap();
        assert!(!c.reset);
        assert_eq!(texts(&c), ["三つ目"]);

        // 画像を付けて書き直したときも、捨てた枝を除く
        let image = json!({"type":"user","uuid":"u5","parentUuid":"a3","message":{"content":[{"type":"image","source":{}},{"type":"text","text":"画像つき"}]}});
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(lines(&[image, say("a5", "u5", "はい5")]).as_bytes()).unwrap();
        let d = read(Some(path.clone()), c.path.clone(), c.offset, None, false, None, c.tip.clone()).unwrap();
        assert!(d.reset);
        assert!(!texts(&d).contains(&"三つ目".to_string()), "{:?}", texts(&d));

        // 書き直した発言の組（u2 と u3、u4 と u5）と、前の枝の読み直し
        assert_eq!(forks(&path), [vec!["u2".to_string(), "u3".into()], vec!["u4".into(), "u5".into()]]);
        assert_eq!(d.entries.iter().find(|e| e.text == "二つ目（直した）").and_then(|e| e.uuid.as_deref()), Some("u3"));
        let old = read_fork(&path, "u2").unwrap();
        assert_eq!(texts(&old), ["一つ目", "はい1", "二つ目", "はい2"]);
        assert_eq!(texts(&read_fork(&path, "u4").unwrap()), ["一つ目", "はい1", "二つ目（直した）", "はい3", "三つ目"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn codex_fork_reads_the_lines_before_the_fork() {
        let root = std::env::temp_dir().join(format!("tower-codex-fork-{}", std::process::id())).join("sessions");
        let day = root.join("2026").join("11").join("05");
        std::fs::create_dir_all(&day).unwrap();
        let meta = |o: u64, id: &str, from: Option<(&str, u64)>| {
            let mut p = json!({"id": id});
            if let Some((f, before)) = from {
                p["forked_from_id"] = json!(f);
                p["forked_from_ordinal_exclusive"] = json!(before);
            }
            json!({"ordinal": o, "type": "session_meta", "payload": p})
        };
        let msg = |o: u64, role: &str, t: &str| {
            let kind = if role == "user" { "input_text" } else { "output_text" };
            json!({"ordinal": o, "type": "response_item", "payload": {"type": "message", "role": role, "content": [{"type": kind, "text": t}]}})
        };
        let lines = |vs: &[Value]| vs.iter().map(|v| format!("{v}
")).collect::<String>();
        let parent = day.join("rollout-2026-11-05T11-09-07-aaa.jsonl");
        std::fs::write(&parent, lines(&[meta(0, "aaa", None), msg(1, "user", "first"), msg(2, "assistant", "1"), msg(3, "user", "second"), msg(4, "assistant", "2")])).unwrap();
        let fork = day.join("rollout-2026-11-05T11-11-39-bbb.jsonl");
        std::fs::write(&fork, lines(&[meta(3, "bbb", Some(("aaa", 3))), msg(4, "user", "second again")])).unwrap();

        assert_eq!(codex_fork(&parent), Some(fork.clone()));
        assert_eq!(codex_fork(&fork), None);
        let c = read(Some(fork.clone()), None, 0, None, false, None, None).unwrap();
        let texts: Vec<_> = c.entries.iter().filter(|e| matches!(e.kind, Kind::User | Kind::Assistant)).map(|e| e.text.clone()).collect();
        assert_eq!(texts, ["first", "1", "second again"]);
        std::fs::remove_dir_all(root.parent().unwrap()).ok();
    }

    #[test]
    fn codex_lines() {
        let item = |p: Value| json!({"type":"response_item","payload":p});
        assert!(kinds(item(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>…"}]}))).is_empty());
        assert!(kinds(item(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for C:/x"}]}))).is_empty());
        assert!(kinds(item(json!({"type":"message","role":"developer","content":[{"type":"input_text","text":"sys"}]}))).is_empty());
        assert_eq!(kinds(item(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"直して"}]}))), vec![(Kind::User, "直して".into())]);
        assert_eq!(kinds(item(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"OK"}]}))), vec![(Kind::Assistant, "OK".into())]);
        assert!(kinds(json!({"type":"event_msg","payload":{"type":"agent_message","message":"OK"}})).is_empty());

        let call = entries_of(&item(json!({"type":"function_call","name":"shell","call_id":"c1","arguments":"{\"command\":[\"powershell\",\"-Command\",\"ls\"]}"})));
        assert_eq!((call[0].tool.as_deref(), call[0].text.as_str(), call[0].id.as_deref()), (Some("shell"), "ls", Some("c1")));
        let custom = entries_of(&item(json!({"type":"custom_tool_call","name":"exec","call_id":"c2","input":"tools.exec_command({cmd:\"ls\"})"})));
        assert_eq!(custom[0].text, "tools.exec_command({cmd:\"ls\"})");
        let out = entries_of(&item(json!({"type":"function_call_output","call_id":"c1","output":"{\"output\":\"a.txt\",\"metadata\":{}}"})));
        assert_eq!((out[0].kind == Kind::Result, out[0].text.as_str(), out[0].id.as_deref()), (true, "a.txt", Some("c1")));
    }

    // Copilot CLI 1.0.98 の ~/.copilot/session-state/<ID>/events.jsonl で見た形
    #[test]
    fn copilot_lines() {
        let ev = |t: &str, d: Value| json!({"type": t, "data": d, "id": "e1", "timestamp": "2026-12-01T06:38:26.375Z", "parentId": null});
        let user = entries_of(&ev("user.message", json!({"content": "直して", "transformedContent": "<current_datetime>…</current_datetime>\n\n直して"})));
        assert_eq!((user[0].kind == Kind::User, user[0].text.as_str(), user[0].at.as_deref()), (true, "直して", Some("2026-12-01T06:38:26.375Z")));

        let calls = entries_of(&ev(
            "assistant.message",
            json!({"content": "", "toolRequests": [
                {"toolCallId": "c1", "name": "view", "arguments": {"path": "C:\\p\\hello.txt"}, "type": "function"},
                {"toolCallId": "c2", "name": "powershell", "arguments": {"command": "echo hi", "description": "Run"}, "type": "function"}
            ]}),
        ));
        let got: Vec<_> = calls.iter().map(|e| (e.kind == Kind::Tool, e.tool.as_deref(), e.text.as_str(), e.id.as_deref())).collect();
        assert_eq!(got, vec![(true, Some("view"), "C:\\p\\hello.txt", Some("c1")), (true, Some("powershell"), "echo hi", Some("c2"))]);
        assert_eq!(kinds(ev("assistant.message", json!({"content": "done", "toolRequests": []}))), vec![(Kind::Assistant, "done".into())]);

        let read = entries_of(&ev("tool.execution_complete", json!({"toolCallId": "c1", "success": true, "result": {"content": "hello\nline2\n"}})));
        assert_eq!((read[0].kind == Kind::Result, read[0].text.as_str(), read[0].id.as_deref(), read[0].error), (true, "hello\nline2", Some("c1"), false));
        // シェルの結果の末尾に付く印は出さない
        let shell = entries_of(&ev(
            "tool.execution_complete",
            json!({"toolCallId": "c2", "success": true, "shellExecution": {"exitCode": 0}, "result": {"content": "hi\n<shellId: 0 completed with exit code 0>"}}),
        ));
        assert_eq!((shell[0].text.as_str(), shell[0].outcome.as_deref()), ("hi", Some("出力 1 行")));
        let failed = entries_of(&ev(
            "tool.execution_complete",
            json!({"toolCallId": "c3", "success": false, "shellExecution": {"exitCode": 2}, "result": {"content": "<shellId: 1 completed with exit code 2>"}}),
        ));
        assert_eq!((failed[0].error, failed[0].outcome.as_deref()), (true, Some("終了コード 2")));

        // ツールの開始は呼び出しの行と同じ内容で、hook やモデルの行は会話ではない
        for t in ["tool.execution_start", "hook.start", "session.start", "assistant.turn_start", "model.response"] {
            assert!(entries_of(&ev(t, json!({"toolCallId": "c1", "content": "x"}))).is_empty(), "{t}");
        }
    }

    #[test]
    fn copilot_hook_paths() {
        // sessionStart は記録の場所を持たず、セッション ID だけを渡す
        let start = path_from_hook(r#"{"sessionId":"784482ed-9ae3-4306-836d-645040a0d6ef","source":"new","cwd":"C:\\p"}"#).unwrap();
        assert!(start.ends_with(Path::new("session-state").join("784482ed-9ae3-4306-836d-645040a0d6ef").join("events.jsonl")), "{start:?}");
        assert!(path_from_hook(r#"{"sessionId":"..\\..\\x"}"#).is_none());
        // agentStop などは記録の場所を camelCase で渡す
        assert!(path_from_hook(r#"{"transcriptPath":"C:\\Users\\a\\.copilot\\session-state\\x\\events.jsonl"}"#).is_some());
    }

    // Antigravity CLI 1.5.1 の ~/.gemini/antigravity-cli/brain/<ID>/.system_generated/logs/transcript_full.jsonl で見た形
    #[test]
    fn antigravity_lines() {
        let user = entries_of(&json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-12-01T08:20:03Z",
            "content": "<USER_REQUEST>\nRead hello.txt\nand tell me.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: …\n</ADDITIONAL_METADATA>"}));
        assert_eq!((user[0].kind == Kind::User, user[0].text.as_str(), user[0].at.as_deref()), (true, "Read hello.txt\nand tell me.", Some("2026-12-01T08:20:03Z")));

        // 呼び出しには ID が無く、結果は呼び出しの次の行から順に入る
        let calls = entries_of(&json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "tool_calls": [{"name": "read_file", "args": {"Path": "C:\\p\\hello.txt"}}, {"name": "run_command", "args": {"CommandLine": "echo hi", "Cwd": "C:\\p"}}]}));
        let got: Vec<_> = calls.iter().map(|e| (e.kind == Kind::Tool, e.tool.as_deref(), e.text.as_str(), e.id.as_deref())).collect();
        assert_eq!(got, vec![(true, Some("read_file"), "C:\\p\\hello.txt", Some("agy-2")), (true, Some("run_command"), "echo hi", Some("agy-3"))]);
        // 1.5.0 までは引数の値を JSON の文字列にして入れていた
        let old = entries_of(&json!({"step_index": 3, "type": "PLANNER_RESPONSE", "tool_calls": [{"name": "run_command", "args": {"CommandLine": "\"echo hello > note.txt\""}}]}));
        assert_eq!(old[0].text, "echo hello > note.txt");

        let read = entries_of(&json!({"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE",
            "content": "Created At: 2026-12-01T17:20:20+09:00\nCompleted At: 2026-12-01T17:20:20+09:00\nShowing lines 1-2 of 2\n1: hello from probe"}));
        assert_eq!((read[0].kind == Kind::Result, read[0].text.as_str(), read[0].id.as_deref(), read[0].error), (true, "Showing lines 1-2 of 2\n1: hello from probe", Some("agy-2"), false));
        let denied = entries_of(&json!({"step_index": 4, "type": "GENERIC", "status": "ERROR", "error": "permission check failed", "content": "Created At: x\nCompleted At: y\n"}));
        assert_eq!((denied[0].text.as_str(), denied[0].error), ("permission check failed", true));

        assert_eq!(kinds(json!({"step_index": 3, "type": "PLANNER_RESPONSE", "thinking": "…", "content": "The first line is `hello`"})), vec![(Kind::Assistant, "The first line is `hello`".into())]);
        assert!(kinds(json!({"step_index": 5, "type": "PLANNER_RESPONSE", "thinking": "…"})).is_empty());
    }

    #[test]
    fn truncates_by_chars() {
        assert_eq!(truncate("あいうえお", 3), "あいう…");
        assert_eq!(truncate("abc", 3), "abc");
    }
}
