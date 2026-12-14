//! OpenCode sessions: a SQLite database (OpenCode 1.2+), opened read-only.
//! OpenCode 2 keeps sessions in `session_v2` (it copies the old `session`
//! rows there) and assistant text in `session_part` or inline in the message.
//! `$OPENCODE_DB`, else the newest `opencode.db` / `opencode-*.db` under
//! `$XDG_DATA_HOME/opencode` or `~/.local/share/opencode` (where OpenCode
//! keeps its data on Windows too). Resumed with `opencode --session <id>`.
//! Ported from upstream ccsession's internal/opencode.

use crate::grep::Matcher;
use crate::session::Session;
use crate::util;
use rusqlite::{params, Connection, OpenFlags};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub const NAME: &str = "opencode";

fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(x) = util::env_nonempty("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(x).join("opencode"));
    }
    if let Some(h) = util::home_dir() {
        dirs.push(h.join(".local").join("share").join("opencode"));
        if cfg!(target_os = "macos") {
            dirs.push(h.join("Library").join("Application Support").join("opencode"));
        }
    }
    dirs.dedup();
    dirs
}

/// The database to read, or None when OpenCode has none here.
pub fn db_path() -> Option<PathBuf> {
    if let Some(p) = util::env_nonempty("OPENCODE_DB") {
        let p = std::path::absolute(&p).unwrap_or_else(|_| PathBuf::from(p));
        return p.is_file().then_some(p);
    }
    let mut best: Option<(i64, PathBuf)> = None;
    for dir in candidate_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let is_db = name == "opencode.db" || (name.starts_with("opencode-") && name.ends_with(".db"));
            let Ok(meta) = e.metadata() else { continue };
            if !is_db || !meta.is_file() {
                continue;
            }
            let mt = util::mtime_ns(&meta);
            if best.as_ref().map(|(b, _)| mt > *b).unwrap_or(true) {
                best = Some((mt, e.path()));
            }
        }
    }
    best.map(|(_, p)| p)
}

fn open(path: &Path) -> Result<Connection, String> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = Connection::open_with_flags(path, flags).map_err(|e| format!("opencode db {}: {e}", path.display()))?;
    let _ = c.busy_timeout(std::time::Duration::from_secs(5));
    let _ = c.pragma_update(None, "query_only", 1);
    Ok(c)
}

fn connect() -> Result<Option<Connection>, String> {
    match db_path() {
        Some(p) => open(&p).map(Some),
        None => Ok(None),
    }
}

/// One `SELECT id, title, directory, time_updated, time_created` row.
type Row = (String, Option<String>, Option<String>, i64, i64);

fn row(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    let ms = |i: usize| r.get::<_, Option<i64>>(i).map(|v| v.unwrap_or(0));
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, ms(3)?, ms(4)?))
}

fn session_of((id, title, dir, updated_ms, created_ms): Row) -> Session {
    let dir = dir.unwrap_or_default();
    let mut s = Session {
        source: NAME.to_string(),
        label: util::sanitize_label(title.as_deref().unwrap_or("")),
        id,
        last_ms: updated_ms,
        created_ms: if created_ms > 0 { created_ms } else { updated_ms },
        ..Default::default()
    };
    if s.label.is_empty() {
        s.label = "(untitled)".into();
    }
    if dir.is_empty() {
        s.cwd_unknown = true;
    } else {
        s.cwd_basename = Path::new(&dir).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| dir.clone());
        s.cwd_exists = Path::new(&dir).is_dir();
        s.cwd = dir;
    }
    s
}

/// The sessions table: OpenCode 2's `session_v2` when there is one, which
/// holds the older sessions too, else `session`.
fn session_table(c: &Connection) -> &'static str {
    if has_table(c, "session_v2") {
        "session_v2"
    } else {
        "session"
    }
}

/// Top-level, unarchived sessions (subagent children are left out), with
/// their message counts.
pub fn scan() -> Result<Vec<Session>, String> {
    let Some(db) = db_path() else { return Ok(Vec::new()) };
    let c = open(&db)?;
    let sql = format!(
        "SELECT id, title, directory, time_updated, time_created FROM {} \
         WHERE parent_id IS NULL AND time_archived IS NULL \
         ORDER BY time_updated DESC, id DESC",
        session_table(&c)
    );
    let mut st = c.prepare(&sql).map_err(|e| format!("opencode: {e}"))?;
    let rows = st
        .query_map([], row)
        .map_err(|e| format!("opencode: {e}"))?;
    let mut sessions: Vec<Session> = rows
        .flatten()
        .filter(|(id, ..)| !id.contains(['\t', '\n', '\r']))
        .map(session_of)
        .collect();
    count_messages(&c, &db, &mut sessions);
    Ok(sessions)
}

const COUNT_CACHE: &str = "counts-opencode.json";
/// Raised when what counts as a message changes, so old counts are redone.
const COUNT_VERSION: u32 = 1;

#[derive(serde::Serialize, Deserialize, Default)]
struct CountCache {
    #[serde(default)]
    version: u32,
    db: String,
    /// Session id -> (its time_updated when counted, message count).
    counts: std::collections::HashMap<String, (i64, usize)>,
}

/// Sets each session's message count, as the preview counts them. A count
/// is kept per session with the session's time_updated, so only sessions
/// that changed since are counted again.
fn count_messages(c: &Connection, db: &Path, sessions: &mut [Session]) {
    let file = util::cache_dir().map(|d| d.join(COUNT_CACHE));
    let db_key = db.to_string_lossy().to_string();
    let mut cache: CountCache = file
        .as_ref()
        .and_then(|f| std::fs::read(f).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|k: &CountCache| k.db == db_key && k.version == COUNT_VERSION)
        .unwrap_or(CountCache { version: COUNT_VERSION, db: db_key, ..Default::default() });
    let mut changed = false;
    for s in sessions.iter_mut() {
        match cache.counts.get(&s.id) {
            Some(&(updated, n)) if updated == s.last_ms => s.messages = n,
            _ => {
                s.messages = all_messages(c, &s.id).map(|m| m.len()).unwrap_or(0);
                cache.counts.insert(s.id.clone(), (s.last_ms, s.messages));
                changed = true;
            }
        }
    }
    let live: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let before = cache.counts.len();
    cache.counts.retain(|id, _| live.contains(id.as_str()));
    changed |= cache.counts.len() != before;
    if let (true, Some(f), Ok(bytes)) = (changed, &file, serde_json::to_vec(&cache)) {
        let _ = util::write_atomic(f, &bytes);
    }
}

pub fn find(id: &str) -> Result<Session, String> {
    let c = connect()?.ok_or("no opencode database found")?;
    let sql = format!(
        "SELECT id, title, directory, time_updated, time_created FROM {} WHERE id = ?1 OR id LIKE ?2 ESCAPE '\\' LIMIT 2",
        session_table(&c)
    );
    let mut st = c.prepare(&sql).map_err(|e| format!("opencode: {e}"))?;
    let prefix = format!("{}%", escape_like(id));
    let found: Vec<Session> = st
        .query_map(params![id, prefix], row)
        .map_err(|e| format!("opencode: {e}"))?
        .flatten()
        .map(session_of)
        .collect();
    if let Some(exact) = found.iter().find(|s| s.id == id) {
        return Ok(exact.clone());
    }
    match found.len() {
        1 => Ok(found.into_iter().next().unwrap()),
        0 => Err(format!("opencode session not found: {id}")),
        _ => Err(format!("several opencode sessions start with {id}; give more of the id")),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Time {
    created: i64,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct MessageData {
    role: String,
    time: Time,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct PartData {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}
#[derive(Deserialize, Default)]
#[serde(default)]
struct ProjectionData {
    text: String,
    time: Time,
    #[serde(deserialize_with = "readable_parts")]
    content: Vec<PartData>,
}

/// The parts that can be read. One of an unknown shape is skipped, so it
/// can't take the message's other text with it.
fn readable_parts<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<PartData>, D::Error> {
    let parts = match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(parts) => parts,
        _ => Vec::new(),
    };
    Ok(parts.into_iter().filter_map(|p| serde_json::from_value(p).ok()).collect())
}

/// Adds a text part to a message's body, on a line of its own.
fn push_text(body: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if !body.is_empty() {
        body.push('\n');
    }
    body.push_str(text);
}

fn has_table(c: &Connection, name: &str) -> bool {
    c.query_row("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1", [name], |_| Ok(()))
        .is_ok()
}

/// Every user/assistant message with text, oldest first: (role, ms, body).
/// Newer databases keep a `session_message` projection. OpenCode 2 puts its
/// assistant text in `session_part`, inline in the message's `content`, or
/// both; they are read in that order, as OpenCode's own search does. Older
/// databases have only messages and their parts.
fn all_messages(c: &Connection, id: &str) -> Result<Vec<(String, i64, String)>, String> {
    let err = |e: rusqlite::Error| format!("opencode: {e}");
    if has_table(c, "session_message") {
        let parts = has_table(c, "session_part");
        let sql = if parts {
            "SELECT m.id, m.type, m.data, p.data FROM session_message m \
             LEFT JOIN session_part p ON p.message_id = m.id AND p.type = 'text' \
             WHERE m.session_id = ?1 AND m.type IN ('user','assistant') ORDER BY m.seq, m.id, p.ordinal"
        } else {
            "SELECT id, type, data, NULL FROM session_message \
             WHERE session_id = ?1 AND type IN ('user','assistant') ORDER BY seq, id"
        };
        let mut st = c.prepare(sql).map_err(err)?;
        let rows = st
            .query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
            })
            .map_err(err)?;
        let mut out: Vec<(String, i64, String)> = Vec::new();
        let mut cur: Option<(String, String, i64, String, Vec<PartData>)> = None; // (msg id, role, ms, body, inline parts)
        let flush = |cur: Option<(String, String, i64, String, Vec<PartData>)>, out: &mut Vec<(String, i64, String)>| {
            if let Some((_, role, ms, mut body, content)) = cur {
                for part in content.iter().filter(|p| p.kind == "text") {
                    push_text(&mut body, &part.text);
                }
                if !body.trim().is_empty() {
                    out.push((role, ms, body));
                }
            }
        };
        for (mid, role, mdata, pdata) in rows.flatten() {
            if cur.as_ref().map(|c| c.0 != mid).unwrap_or(true) {
                flush(cur.take(), &mut out);
                let d: ProjectionData = serde_json::from_str(&mdata).unwrap_or_default();
                cur = Some((mid, role, d.time.created, d.text, d.content));
            }
            if let (Some(c), Some(p)) = (cur.as_mut(), pdata) {
                if let Ok(part) = serde_json::from_str::<PartData>(&p) {
                    push_text(&mut c.3, &part.text);
                }
            }
        }
        flush(cur.take(), &mut out);
        if !out.is_empty() || !has_table(c, "message") {
            return Ok(out);
        }
    }
    let mut st = c
        .prepare(
            "SELECT m.id, m.data, p.data FROM message m LEFT JOIN part p ON p.message_id = m.id \
             WHERE m.session_id = ?1 ORDER BY m.time_created, m.id, p.id",
        )
        .map_err(err)?;
    let rows = st
        .query_map([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))
        .map_err(err)?;
    let mut out: Vec<(String, i64, String)> = Vec::new();
    let mut cur: Option<(String, String, i64, String)> = None; // (msg id, role, ms, body)
    let flush = |cur: Option<(String, String, i64, String)>, out: &mut Vec<(String, i64, String)>| {
        if let Some((_, role, ms, body)) = cur {
            if (role == "user" || role == "assistant") && !body.trim().is_empty() {
                out.push((role, ms, body));
            }
        }
    };
    for (mid, mdata, pdata) in rows.flatten() {
        if cur.as_ref().map(|c| c.0 != mid).unwrap_or(true) {
            flush(cur.take(), &mut out);
            let md: MessageData = serde_json::from_str(&mdata).unwrap_or_default();
            cur = Some((mid, md.role, md.time.created, String::new()));
        }
        if let (Some(c), Some(p)) = (cur.as_mut(), pdata) {
            if let Ok(part) = serde_json::from_str::<PartData>(&p) {
                if part.kind == "text" {
                    push_text(&mut c.3, &part.text);
                }
            }
        }
    }
    flush(cur.take(), &mut out);
    Ok(out)
}

/// The last `limit` messages, the first message's time, and the count.
type Msgs = Vec<(String, i64, String)>;

/// The first and last `limit` messages, the first one's time, the count.
pub fn messages(id: &str, limit: usize) -> Result<(Msgs, Msgs, i64, usize), String> {
    let c = connect()?.ok_or("no opencode database found")?;
    let all = all_messages(&c, id)?;
    let started = all.first().map(|m| m.1).unwrap_or(0);
    let total = all.len();
    let head = all.iter().take(limit).cloned().collect();
    let tail = all.into_iter().skip(total.saturating_sub(limit)).collect();
    Ok((head, tail, started, total))
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// SQLite's LIKE folds ASCII case only; for anything else (and regexes)
/// every session is checked in Rust instead of prefiltered in SQL. So is a
/// path: its slashes match either way, and `\` is escaped in the stored JSON.
fn prefilter_usable(query: &str, regex: bool) -> bool {
    !regex && query.is_ascii() && !query.contains(['"', '\\', '/', '\n', '\r'])
}

/// Ids of the sessions whose title or message text matches.
pub fn grep(query: &str, regex: bool) -> Result<HashSet<String>, String> {
    let matcher = Matcher::new(query, regex)?;
    let Some(c) = connect()? else { return Ok(HashSet::new()) };
    let err = |e: rusqlite::Error| format!("opencode: {e}");
    let roots: Vec<(String, String)> = if prefilter_usable(query, regex) {
        let like = format!("%{}%", escape_like(query));
        let mut text = Vec::new();
        if has_table(&c, "part") && has_table(&c, "message") {
            text.push("EXISTS (SELECT 1 FROM part p JOIN message m ON p.message_id = m.id WHERE m.session_id = s.id AND p.data LIKE ?1 ESCAPE '\\')");
        }
        if has_table(&c, "session_message") {
            text.push("EXISTS (SELECT 1 FROM session_message sm WHERE sm.session_id = s.id AND sm.data LIKE ?1 ESCAPE '\\')");
        }
        if has_table(&c, "session_part") {
            text.push("EXISTS (SELECT 1 FROM session_part sp WHERE sp.session_id = s.id AND sp.type = 'text' AND sp.data LIKE ?1 ESCAPE '\\')");
        }
        let text: String = text.iter().map(|t| format!(" OR {t}")).collect();
        let sql = format!(
            "SELECT id, COALESCE(title,'') FROM {} s WHERE s.parent_id IS NULL AND s.time_archived IS NULL AND ( \
             s.title LIKE ?1 ESCAPE '\\'{text})",
            session_table(&c)
        );
        let mut st = c.prepare(&sql).map_err(err)?;
        let rows: Vec<_> = st.query_map([like], |r| Ok((r.get(0)?, r.get(1)?))).map_err(err)?.flatten().collect();
        rows
    } else {
        let sql = format!(
            "SELECT id, COALESCE(title,'') FROM {} WHERE parent_id IS NULL AND time_archived IS NULL",
            session_table(&c)
        );
        let mut st = c.prepare(&sql).map_err(err)?;
        let rows: Vec<_> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(err)?.flatten().collect();
        rows
    };
    let mut hits = HashSet::new();
    for (id, title) in roots {
        if matcher.hits_one(&title) {
            hits.insert(id);
            continue;
        }
        if all_messages(&c, &id)?.iter().any(|(_, _, body)| matcher.hits_one(body)) {
            hits.insert(id);
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(with_projection: bool) -> PathBuf {
        let p = std::env::temp_dir().join(format!("ccs-oc-{}-{}.db", std::process::id(), with_projection));
        let _ = std::fs::remove_file(&p);
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL DEFAULT '', title TEXT NOT NULL DEFAULT '', time_created INTEGER NOT NULL DEFAULT 0, time_updated INTEGER NOT NULL DEFAULT 0, time_archived INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL DEFAULT 0, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL, data TEXT NOT NULL);
             INSERT INTO session VALUES ('ses_aaa', NULL, '/tmp', 'Refactor parser', 1, 2000, NULL);
             INSERT INTO session VALUES ('ses_child', 'ses_aaa', '/tmp', 'subagent', 1, 3000, NULL);
             INSERT INTO session VALUES ('ses_old', NULL, '/tmp', 'Archived one', 1, 1000, 5);
             INSERT INTO message VALUES ('m1', 'ses_aaa', 10, '{\"role\":\"user\",\"time\":{\"created\":10}}');
             INSERT INTO message VALUES ('m2', 'ses_aaa', 20, '{\"role\":\"assistant\",\"time\":{\"created\":20}}');
             INSERT INTO part VALUES ('p1', 'm1', 'ses_aaa', '{\"type\":\"text\",\"text\":\"split the tokenizer\"}');
             INSERT INTO part VALUES ('p2', 'm2', 'ses_aaa', '{\"type\":\"tool\",\"tool\":\"bash\"}');
             INSERT INTO part VALUES ('p3', 'm2', 'ses_aaa', '{\"type\":\"text\",\"text\":\"Done: Lexer is separate\"}');",
        )
        .unwrap();
        if with_projection {
            c.execute_batch(
                "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL, seq INTEGER NOT NULL);
                 INSERT INTO session_message VALUES ('s1','ses_aaa','user','{\"text\":\"projected question\",\"time\":{\"created\":11}}',1);",
            )
            .unwrap();
        }
        p
    }

    // One test: OPENCODE_DB is process-wide, so the cases run in sequence.
    #[test]
    fn reads_sessions_messages_and_grep() {
        let p = fixture(false);
        std::env::set_var("OPENCODE_DB", &p);
        let ss = scan().unwrap();
        assert_eq!(ss.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["ses_aaa"]);
        assert_eq!(ss[0].label, "Refactor parser");
        let (head, msgs, started, total) = messages("ses_aaa", 30).unwrap();
        assert_eq!((started, total), (10, 2));
        assert_eq!(msgs[1].2, "Done: Lexer is separate");
        assert_eq!(head.len(), 2);
        let (head, tail, _, _) = messages("ses_aaa", 1).unwrap();
        assert_eq!((head[0].1, tail[0].2.as_str()), (10, "Done: Lexer is separate"));
        assert!(ss[0].created_ms > 0);
        assert!(grep("lexer", false).unwrap().contains("ses_aaa")); // case-insensitive
        assert!(grep("nothing like this", false).unwrap().is_empty());
        assert!(grep("tokeni[sz]er", true).unwrap().contains("ses_aaa"));
        assert_eq!(find("ses_a").unwrap().id, "ses_aaa");

        let p2 = fixture(true);
        std::env::set_var("OPENCODE_DB", &p2);
        let (_, msgs, _, total) = messages("ses_aaa", 30).unwrap();
        assert_eq!((total, msgs[0].2.as_str()), (1, "projected question"));

        // OpenCode 2: sessions in session_v2, assistant text in session_part.
        let p3 = std::env::temp_dir().join(format!("ccs-oc-{}-v2.db", std::process::id()));
        let _ = std::fs::remove_file(&p3);
        let c = Connection::open(&p3).unwrap();
        c.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, title TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL, title TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, time_archived INTEGER);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, data TEXT NOT NULL);
             INSERT INTO session VALUES ('ses_v1only', NULL, '/tmp', 'Deleted in v2', 1, 9000, NULL);
             INSERT INTO session_v2 VALUES ('ses_new', NULL, '/tmp', 'Shader port', 5, 6000, NULL);
             INSERT INTO session_v2 VALUES ('ses_sub', 'ses_new', '/tmp', 'subagent', 5, 7000, NULL);
             INSERT INTO session_message VALUES ('m1','ses_new','user',1,'{\"text\":\"port the bloom pass\",\"time\":{\"created\":50}}');
             INSERT INTO session_message VALUES ('m2','ses_new','assistant',2,'{\"content\":[],\"time\":{\"created\":60}}');
             INSERT INTO session_message VALUES ('m3','ses_new','idle',3,'{\"time\":{\"created\":70}}');
             INSERT INTO session_part VALUES ('m2','ses_new',0,'reasoning','{\"type\":\"reasoning\",\"text\":\"secret\"}');
             INSERT INTO session_part VALUES ('m2','ses_new',1,'text','{\"type\":\"text\",\"text\":\"Bloom is in\"}');
             INSERT INTO session_part VALUES ('m2','ses_new',2,'text','{\"type\":\"text\",\"text\":\"and tonemapped\"}');",
        )
        .unwrap();
        drop(c);
        std::env::set_var("OPENCODE_DB", &p3);
        let ss = scan().unwrap();
        assert_eq!(ss.iter().map(|s| (s.id.as_str(), s.messages)).collect::<Vec<_>>(), [("ses_new", 2)]);
        assert_eq!(ss[0].label, "Shader port");
        let (head, _, started, total) = messages("ses_new", 30).unwrap();
        assert_eq!((started, total), (50, 2));
        assert_eq!((head[1].0.as_str(), head[1].2.as_str()), ("assistant", "Bloom is in\nand tonemapped"));
        assert!(grep("TONEMAPPED", false).unwrap().contains("ses_new"));
        assert!(grep("tone.apped", true).unwrap().contains("ses_new"));
        assert!(grep("secret", false).unwrap().is_empty()); // reasoning is not searched
        assert_eq!(find("ses_n").unwrap().id, "ses_new");
        assert!(find("ses_v1only").is_err());

        // Assistant text inline in `content`, alone and next to session_part,
        // with a part that can't be read.
        let c = Connection::open(&p3).unwrap();
        c.execute_batch(
            "INSERT INTO session_v2 VALUES ('ses_inline', NULL, '/tmp', 'Inline', 5, 5000, NULL);
             INSERT INTO session_message VALUES ('i1','ses_inline','user',1,'{\"text\":\"sort the atlas\",\"time\":{\"created\":80}}');
             INSERT INTO session_message VALUES ('i2','ses_inline','assistant',2,'{\"content\":[{\"type\":\"reasoning\",\"text\":\"hidden\"},{\"type\":\"text\",\"text\":\"Atlas sorted\"},{\"type\":\"tool\",\"name\":\"bash\"},{\"type\":\"text\",\"text\":null},{\"type\":\"text\",\"text\":\"by height\"}],\"time\":{\"created\":90}}');
             INSERT INTO session_message VALUES ('i3','ses_inline','assistant',3,'{\"content\":[{\"type\":\"text\",\"text\":\"second\"}],\"time\":{\"created\":95}}');
             INSERT INTO session_part VALUES ('i3','ses_inline',0,'text','{\"type\":\"text\",\"text\":\"first\"}');",
        )
        .unwrap();
        drop(c);
        let (head, _, _, total) = messages("ses_inline", 30).unwrap();
        assert_eq!(total, 3);
        assert_eq!((head[1].1, head[1].2.as_str()), (90, "Atlas sorted\nby height"));
        assert_eq!(head[2].2, "first\nsecond");
        assert!(grep("atlas sorted", false).unwrap().contains("ses_inline"));
        assert!(grep("hidden", false).unwrap().is_empty());

        std::env::remove_var("OPENCODE_DB");
        let _ = std::fs::remove_file(p);
        let _ = std::fs::remove_file(p2);
        let _ = std::fs::remove_file(p3);
    }
}
