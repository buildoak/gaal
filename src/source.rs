//! Streaming reads of source traces. The index always records physical file
//! sizes; decoded byte positions are meaningful only within one archive read.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::db::queries::{codex_thread_id, get_session};
use crate::discovery::codex::{read_codex_head, rollout_uuid, truncate_codex_id};
use crate::error::GaalError;

/// Check a source before using an existing cache or starting generation. The
/// renderer also verifies the actual parsed stream before overriding its ID.
pub(crate) fn validate_codex_source(
    conn: &Connection,
    id: &str,
    path: &Path,
) -> Result<(), GaalError> {
    let header = read_codex_head(path);
    if header.id.is_none() && crate::parser::detect_engine(path)? != crate::parser::Engine::Codex {
        return Err(GaalError::ParseError(format!(
            "Codex source identity does not match session {id}. The source belongs to another engine."
        )));
    }
    validate_codex_identity(Some(conn), Some(id), path, header.id.as_deref())
}

/// Compare every available full identity. A short suffix is only a lookup key
/// and can be shared by two unrelated native threads. Older headerless rollouts
/// retain their filename as the native identity.
pub(crate) fn validate_codex_identity(
    conn: Option<&Connection>,
    id: Option<&str>,
    path: &Path,
    header: Option<&str>,
) -> Result<(), GaalError> {
    let conflict = || {
        let expected = id.map_or_else(
            || "its rollout filename".to_owned(),
            |id| format!("session {id}"),
        );
        GaalError::ParseError(format!(
            "Codex source identity does not match {expected}. Check the rollout before reindexing."
        ))
    };
    let filename = rollout_uuid(path);
    let observed = header.filter(|s| !s.is_empty()).or(filename);
    if filename
        .zip(observed)
        .is_some_and(|(file, native)| !file.eq_ignore_ascii_case(native))
    {
        return Err(conflict());
    }
    let Some(id) = id else {
        return Ok(());
    };
    if let Some(conn) = conn {
        if let Some(row) = get_session(conn, id)? {
            if row.engine != "codex" {
                return Err(conflict());
            }
            if let Some(expected) = codex_thread_id(conn, id, Path::new(&row.jsonl_path))? {
                return if observed.is_some_and(|native| expected.eq_ignore_ascii_case(native)) {
                    Ok(())
                } else {
                    Err(conflict())
                };
            }
        }
    }
    if observed.is_some_and(|native| {
        !native.eq_ignore_ascii_case(id) && !truncate_codex_id(native).eq_ignore_ascii_case(id)
    }) {
        return Err(conflict());
    }
    Ok(())
}

/// Follow a Codex archive move for read-only consumers between index runs.
/// Keep the indexed path when missing so existing error reporting still works.
pub fn current_path(engine: &str, path: &str) -> PathBuf {
    if engine == "codex" {
        if let Some(resolved) = crate::discovery::codex::resolve_rollout_path(Path::new(path)) {
            return resolved;
        }
    }
    PathBuf::from(path)
}

/// Whether a rollout requires a full, streaming Zstandard decode.
pub fn is_compressed(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "zst")
}

/// Open one source without materializing an uncompressed file or invoking a
/// shell. Preserve decoder errors, including a truncated final frame.
pub fn open_jsonl(path: &Path) -> io::Result<Box<dyn BufRead>> {
    jsonl_reader(File::open(path)?, path)
}

pub(crate) fn jsonl_reader<'a>(
    reader: impl Read + 'a,
    path: &Path,
) -> io::Result<Box<dyn BufRead + 'a>> {
    if is_compressed(path) {
        let decoder = zstd::stream::read::Decoder::new(reader)?;
        return Ok(Box::new(BufReader::new(decoder)));
    }
    Ok(Box::new(BufReader::new(reader)))
}
