//! Antigravity CLI token usage, read from its own conversation files.
//!
//! Each conversation is a SQLite file, `<agy dir>/conversations/<id>.db`. Its `gen_metadata` table
//! holds one record per model call, and its `steps` table says when each step ran. Both are
//! protocol buffers that Antigravity doesn't document, so only the few fields needed here are
//! read, and anything that doesn't look right is skipped rather than guessed at:
//!
//! - `gen_metadata.data`: field 4 is the call's ID; field 1 → 4 has the token counts: 2 is new
//!   input, 3 is output (thinking and answer together), 5 is context read back from the cache.
//! - `steps.metadata`: field 12 is the ID of the call that produced the step; field 1 is the
//!   step's time as seconds (field 1) and nanoseconds (field 2).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use rusqlite::{Connection, OpenFlags};

use crate::env;

/// One model call.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    /// Milliseconds since the epoch.
    pub at: i64,
    pub key: String,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
}

pub fn dir() -> PathBuf {
    env::home_dir().join(".gemini/antigravity-cli")
}

// --- Protocol buffers: just enough to walk the fields ---------------------------------------------

enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*at)?;
        *at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// Every field of one message, or None if the bytes aren't a well-formed message.
fn fields(bytes: &[u8]) -> Option<Vec<(u64, Value<'_>)>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let key = varint(bytes, &mut at)?;
        let value = match key & 7 {
            0 => Value::Varint(varint(bytes, &mut at)?),
            1 => {
                at = at.checked_add(8).filter(|end| *end <= bytes.len())?;
                continue;
            }
            2 => {
                let len = usize::try_from(varint(bytes, &mut at)?).ok()?;
                let end = at.checked_add(len).filter(|end| *end <= bytes.len())?;
                let slice = &bytes[at..end];
                at = end;
                Value::Bytes(slice)
            }
            5 => {
                at = at.checked_add(4).filter(|end| *end <= bytes.len())?;
                continue;
            }
            _ => return None,
        };
        found.push((key >> 3, value));
    }
    Some(found)
}

fn bytes_at<'a>(message: &[(u64, Value<'a>)], number: u64) -> Option<&'a [u8]> {
    message.iter().find_map(|(n, v)| match v {
        Value::Bytes(b) if *n == number => Some(*b),
        _ => None,
    })
}

fn number_at(message: &[(u64, Value<'_>)], number: u64) -> Option<u64> {
    message.iter().find_map(|(n, v)| match v {
        Value::Varint(x) if *n == number => Some(*x),
        _ => None,
    })
}

fn text_at(message: &[(u64, Value<'_>)], number: u64) -> Option<String> {
    String::from_utf8(bytes_at(message, number)?.to_vec()).ok().filter(|text| !text.is_empty())
}

/// The call's ID and token counts from a `gen_metadata` record.
fn generation(data: &[u8]) -> Option<(String, u64, u64, u64)> {
    let record = fields(data)?;
    let id = text_at(&record, 4)?;
    let usage = fields(bytes_at(&fields(bytes_at(&record, 1)?)?, 4)?)?;
    let (input, output, cached) = (number_at(&usage, 2).unwrap_or(0), number_at(&usage, 3).unwrap_or(0), number_at(&usage, 5).unwrap_or(0));
    (input + output + cached > 0).then_some((id, input, output, cached))
}

/// The call ID and time (milliseconds) of a `steps` record.
fn step_time(metadata: &[u8]) -> Option<(String, i64)> {
    let record = fields(metadata)?;
    let id = text_at(&record, 12)?;
    let stamp = fields(bytes_at(&record, 1)?)?;
    let seconds = i64::try_from(number_at(&stamp, 1)?).ok()?;
    let nanos = i64::try_from(number_at(&stamp, 2).unwrap_or(0)).ok()?;
    // A time before 2001 or after 2100 means these aren't the fields we think they are.
    (1_000_000_000..4_100_000_000).contains(&seconds).then_some((id, seconds * 1000 + nanos / 1_000_000))
}

// --- Reading a conversation -----------------------------------------------------------------------

fn open(path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Ok(db) = Connection::open_with_flags(path, flags) {
        return Some(db);
    }
    // A database that can't be opened normally (for example, one that is read-only and has a
    // write-ahead log we can't join) is read as it was last saved.
    let uri = format!("file:{}?immutable=1", path.display().to_string().replace('?', "%3f").replace('#', "%23"));
    Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI).ok()
}

fn read_conversation(path: &Path, conversation: &str) -> Vec<Reply> {
    let Some(db) = open(path) else { return Vec::new() };
    let mut times: HashMap<String, i64> = HashMap::new();
    if let Ok(mut statement) = db.prepare("SELECT metadata FROM steps WHERE metadata IS NOT NULL") {
        if let Ok(rows) = statement.query_map([], |row| row.get::<_, Vec<u8>>(0)) {
            for metadata in rows.flatten() {
                if let Some((id, at)) = step_time(&metadata) {
                    times.entry(id).and_modify(|first| *first = (*first).min(at)).or_insert(at);
                }
            }
        }
    }
    let mut replies = Vec::new();
    if let Ok(mut statement) = db.prepare("SELECT idx, data FROM gen_metadata WHERE data IS NOT NULL ORDER BY idx") {
        if let Ok(rows) = statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))) {
            for (index, data) in rows.flatten() {
                let Some((id, input, output, cached)) = generation(&data) else { continue };
                // A call with no step to say when it happened can't be placed in a day, so it's left out.
                let Some(at) = times.get(&id) else { continue };
                replies.push(Reply { at: *at, key: format!("{conversation}:{index}"), input, output, cached });
            }
        }
    }
    replies
}

type Stamp = (SystemTime, u64, Option<SystemTime>, u64);
type Cache = HashMap<PathBuf, (Stamp, Vec<Reply>)>;
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = fs::metadata(path).ok()?;
    // New replies of a chat that's open now sit in the write-ahead file until it's next saved.
    let wal = fs::metadata(path.with_extension("db-wal")).ok();
    Some((meta.modified().ok()?, meta.len(), wal.as_ref().and_then(|m| m.modified().ok()), wal.map_or(0, |m| m.len())))
}

/// Every model call in conversations changed since `since`, with those from before `since_ms` dropped.
pub fn replies(root: &Path, since: SystemTime, since_ms: i64) -> Vec<Reply> {
    let Ok(entries) = fs::read_dir(root.join("conversations")) else { return Vec::new() };
    let mut all = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(conversation) = name.strip_suffix(".db") else { continue };
        let Some(now) = stamp(&path) else { continue };
        if now.0.max(now.2.unwrap_or(SystemTime::UNIX_EPOCH)) < since {
            continue;
        }
        let known = CACHE.lock().unwrap().get_or_insert_with(HashMap::new).get(&path).cloned();
        let found = match known {
            Some((old, found)) if old == now => found,
            _ => {
                let found = read_conversation(&path, conversation);
                CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(path.clone(), (now, found.clone()));
                found
            }
        };
        all.extend(found.into_iter().filter(|reply| reply.at >= since_ms));
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_varint(mut n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    fn number(field: u64, n: u64) -> Vec<u8> {
        [encode_varint(field << 3), encode_varint(n)].concat()
    }

    fn message(field: u64, body: &[u8]) -> Vec<u8> {
        [encode_varint(field << 3 | 2), encode_varint(body.len() as u64), body.to_vec()].concat()
    }

    fn gen_record(id: &str, input: u64, output: u64, cached: u64) -> Vec<u8> {
        let mut usage = [number(1, 1534), number(2, input), number(3, output)].concat();
        if cached > 0 {
            usage.extend(number(5, cached));
        }
        usage.extend(number(9, output / 2));
        let inner = [number(3, 1534), message(4, &usage)].concat();
        [message(1, &inner), message(4, id.as_bytes()), message(19, b"gemini-4-neon")].concat()
    }

    fn step_record(id: &str, seconds: u64, nanos: u64) -> Vec<u8> {
        let stamp = [number(1, seconds), number(2, nanos)].concat();
        [message(1, &stamp), number(3, 4), message(12, id.as_bytes())].concat()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ai-workbench-test-agy-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("conversations")).unwrap();
        dir
    }

    fn conversation(root: &Path, id: &str, generations: &[Vec<u8>], steps: &[Vec<u8>]) {
        let db = Connection::open(root.join(format!("conversations/{id}.db"))).unwrap();
        db.execute_batch("CREATE TABLE gen_metadata (idx integer, data blob, size integer, PRIMARY KEY (idx)); CREATE TABLE steps (idx integer, metadata blob, PRIMARY KEY (idx));").unwrap();
        for (i, data) in generations.iter().enumerate() {
            db.execute("INSERT INTO gen_metadata (idx, data, size) VALUES (?1, ?2, 0)", rusqlite::params![i as i64, data]).unwrap();
        }
        for (i, metadata) in steps.iter().enumerate() {
            db.execute("INSERT INTO steps (idx, metadata) VALUES (?1, ?2)", rusqlite::params![i as i64, metadata]).unwrap();
        }
    }

    #[test]
    fn reads_token_counts_and_times() {
        let record = gen_record("call-1", 2641, 102, 11745);
        assert_eq!(generation(&record), Some(("call-1".into(), 2641, 102, 11745)));
        assert_eq!(generation(&gen_record("call-2", 13802, 231, 0)), Some(("call-2".into(), 13802, 231, 0)));
        assert_eq!(step_time(&step_record("call-1", 1_797_455_004, 488_526_000)), Some(("call-1".into(), 1_797_455_004_488)));
        // Not Antigravity's records, or damaged ones: nothing is read.
        assert_eq!(generation(b"\xff\xff\xff"), None);
        assert_eq!(generation(&gen_record("call-3", 0, 0, 0)), None);
        assert_eq!(step_time(&step_record("call-1", 12, 0)), None);
        assert_eq!(step_time(&record[..record.len() / 2]), None);
    }

    #[test]
    fn totals_come_from_every_conversation_changed_lately() {
        let root = scratch("replies");
        conversation(&root, "aaaa", &[gen_record("c1", 100, 10, 0), gen_record("c2", 50, 20, 100), gen_record("lost", 5, 5, 5)],
            &[step_record("c1", 1_797_455_004, 0), step_record("c1", 1_797_455_001, 0), step_record("c2", 1_797_455_100, 0)]);
        conversation(&root, "bbbb", &[gen_record("c1", 7, 3, 0)], &[step_record("c1", 1_797_455_500, 0)]);
        let mut found = replies(&root, SystemTime::now() - std::time::Duration::from_secs(60), 0);
        found.sort_by_key(|r| r.at);
        assert_eq!(found, vec![
            Reply { at: 1_797_455_001_000, key: "aaaa:0".into(), input: 100, output: 10, cached: 0 },
            Reply { at: 1_797_455_100_000, key: "aaaa:1".into(), input: 50, output: 20, cached: 100 },
            Reply { at: 1_797_455_500_000, key: "bbbb:0".into(), input: 7, output: 3, cached: 0 },
        ], "the earliest step gives a call's time, and a call with no step is left out");
        let recent = replies(&root, SystemTime::now() - std::time::Duration::from_secs(60), 1_797_455_100_000);
        assert_eq!(recent.len(), 2, "replies from before the window are dropped");
        assert!(replies(&root, SystemTime::now() + std::time::Duration::from_secs(3600), 0).is_empty(), "old conversations aren't opened");
        assert!(replies(&root.join("missing"), SystemTime::UNIX_EPOCH, 0).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_changed_conversation_is_read_again() {
        let root = scratch("changed");
        conversation(&root, "cccc", &[gen_record("c1", 10, 1, 0)], &[step_record("c1", 1_797_455_004, 0)]);
        let since = SystemTime::now() - std::time::Duration::from_secs(60);
        assert_eq!(replies(&root, since, 0).len(), 1);
        let db = Connection::open(root.join("conversations/cccc.db")).unwrap();
        db.execute("INSERT INTO gen_metadata (idx, data, size) VALUES (1, ?1, 0)", [gen_record("c2", 20, 2, 0)]).unwrap();
        db.execute("INSERT INTO steps (idx, metadata) VALUES (1, ?1)", [step_record("c2", 1_797_455_050, 0)]).unwrap();
        assert_eq!(replies(&root, since, 0).len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    /// Reads this computer's real Antigravity conversations. Run with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads the Antigravity CLI conversations on this machine"]
    fn reads_this_computers_conversations() {
        let week = std::time::Duration::from_secs(8 * 24 * 3600);
        let since_ms = crate::usage::now_ms() - week.as_millis() as i64;
        let found = replies(&dir(), SystemTime::now() - week, since_ms);
        let (input, output, cached): (u64, u64, u64) = found.iter().fold((0, 0, 0), |t, r| (t.0 + r.input, t.1 + r.output, t.2 + r.cached));
        println!("{} calls: input {input}, output {output}, cached {cached}", found.len());
        let newest = found.iter().map(|r| r.at).max().unwrap_or(0);
        println!("newest call {} minutes ago", (crate::usage::now_ms() - newest) / 60_000);
        assert!(!found.is_empty(), "no Antigravity calls found; has agy been used in the last week?");
        assert!(found.iter().all(|r| r.at > since_ms && r.at <= crate::usage::now_ms() + 3_600_000), "times should be sensible");
    }

    #[test]
    fn a_file_that_is_not_a_database_is_skipped() {
        let root = scratch("broken");
        fs::write(root.join("conversations/dddd.db"), "not a database at all").unwrap();
        assert!(replies(&root, SystemTime::UNIX_EPOCH, 0).is_empty());
        fs::remove_dir_all(root).unwrap();
    }
}
