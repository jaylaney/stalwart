/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! `upgrade-store-inspector [tokens | leak-scan --markers <file> | raw-scan --markers <file> |
//! terms --markers <file>]
//! --db <rocksdb directory> --scratch <empty directory>`
//!
//! Opens a stopped store read-only. Without a subcommand it prints field 152 of every account
//! (presence, length, first byte) and every Principal/document-0 blob link, in the format of
//! `render`. `tokens` prints the grant ids of every account's token record (field 153), in the
//! format of `render_tokens`. `leak-scan` walks every column family's keys and values, decodes
//! the server's value encodings and counts the markers of the marker file by label, in the
//! format of `Scan::render`. `raw-scan` reads every file under the store directory byte by
//! byte, without opening the store, and counts the markers by label and kind of file, in the
//! format of `RawScan::render`. `terms` counts the search index's term keys (column family
//! `z`) by index and account and, for each marker with a 16-hex token, the keys of that token,
//! in the format of `TermScan::render`. RocksDB's info log goes to the scratch directory, so the
//! store's own files are left as they were.

use rocksdb::{DB, IteratorMode, Options};
use std::{path::PathBuf, process::ExitCode};
use upgrade_store_inspector::{
    BLOB_LINK_CF, PROPERTY_CF,
    leak::{Decoder, Scan, parse_markers},
    manifest, principal_link,
    raw::RawScan,
    render,
    terms::{TERM_CF, TermScan},
    tokens::{TokenGrants, render_tokens, token_record_account, token_record_grants},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Inspect,
    Tokens,
    LeakScan,
    RawScan,
    Terms,
}

struct Arguments {
    command: Command,
    db: PathBuf,
    scratch: PathBuf,
    markers: Option<PathBuf>,
}

fn arguments() -> Result<Arguments, String> {
    let mut args = std::env::args().skip(1).peekable();
    let command = match args.peek().map(String::as_str) {
        Some("tokens") => Command::Tokens,
        Some("leak-scan") => Command::LeakScan,
        Some("raw-scan") => Command::RawScan,
        Some("terms") => Command::Terms,
        _ => Command::Inspect,
    };
    if command != Command::Inspect {
        args.next();
    }
    let (mut db, mut scratch, mut markers) = (None, None, None);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("a flag lacks its value")?;
        match flag.as_str() {
            "--db" => db = Some(PathBuf::from(value)),
            "--scratch" => scratch = Some(PathBuf::from(value)),
            "--markers"
                if matches!(
                    command,
                    Command::LeakScan | Command::RawScan | Command::Terms
                ) =>
            {
                markers = Some(PathBuf::from(value))
            }
            _ => return Err("unknown flag".into()),
        }
    }
    let db = db.ok_or("--db is required")?;
    let scratch = scratch.ok_or("--scratch is required")?;
    if matches!(
        command,
        Command::LeakScan | Command::RawScan | Command::Terms
    ) && markers.is_none()
    {
        return Err("--markers is required".into());
    }
    if !db.join("CURRENT").is_file() {
        return Err("--db is not a RocksDB directory".into());
    }
    let empty = std::fs::read_dir(&scratch)
        .map_err(|_| "--scratch is not a directory")?
        .next()
        .is_none();
    if !empty {
        return Err("--scratch is not empty".into());
    }
    Ok(Arguments {
        command,
        db,
        scratch,
        markers,
    })
}

fn open(arguments: &Arguments) -> Result<(DB, Vec<String>), String> {
    let mut options = Options::default();
    options.set_db_log_dir(&arguments.scratch);
    let families = DB::list_cf(&options, &arguments.db).map_err(|err| format!("list: {err}"))?;
    for wanted in [PROPERTY_CF, BLOB_LINK_CF] {
        if !families.iter().any(|family| family == wanted) {
            return Err(format!("column family {wanted} is missing"));
        }
    }
    let db = DB::open_cf_for_read_only(&options, &arguments.db, &families, false)
        .map_err(|err| format!("open: {err}"))?;
    Ok((db, families))
}

fn inspect(db: &DB) -> Result<String, String> {
    let mut manifests = Vec::new();
    let property = db.cf_handle(PROPERTY_CF).ok_or("no property handle")?;
    for item in db.iterator_cf(&property, IteratorMode::Start) {
        let (key, value) = item.map_err(|err| format!("read p: {err}"))?;
        if let Some(found) = manifest(&key, &value) {
            manifests.push(found);
        }
    }
    let mut links = Vec::new();
    let link = db.cf_handle(BLOB_LINK_CF).ok_or("no blob link handle")?;
    for item in db.iterator_cf(&link, IteratorMode::Start) {
        let (key, _) = item.map_err(|err| format!("read k: {err}"))?;
        if let Some(found) = principal_link(&key) {
            links.push(found);
        }
    }
    Ok(render(&manifests, &links))
}

fn tokens(db: &DB) -> Result<String, String> {
    let mut records = Vec::new();
    let property = db.cf_handle(PROPERTY_CF).ok_or("no property handle")?;
    for item in db.iterator_cf(&property, IteratorMode::Start) {
        let (key, value) = item.map_err(|err| format!("read p: {err}"))?;
        if let Some(account_id) = token_record_account(&key) {
            let grants = token_record_grants(&value)
                .map_err(|err| format!("account {account_id}: {err}"))?;
            records.push(TokenGrants { account_id, grants });
        }
    }
    Ok(render_tokens(&records))
}

fn leak_scan(db: &DB, families: &[String], markers: &PathBuf) -> Result<String, String> {
    let text = std::fs::read_to_string(markers).map_err(|_| "the marker file is unreadable")?;
    let markers = parse_markers(&text)?;
    let decoder = Decoder::new()?;
    let mut scan = Scan::default();
    for family in families {
        scan.family(family);
        let handle = db
            .cf_handle(family)
            .ok_or_else(|| format!("no handle for {family}"))?;
        for item in db.iterator_cf(&handle, IteratorMode::Start) {
            let (key, value) = item.map_err(|err| format!("read {family}: {err}"))?;
            scan.add(&decoder, &markers, family, &key, &value);
        }
    }
    Ok(scan.render())
}

fn terms(db: &DB, markers: &PathBuf) -> Result<String, String> {
    let text = std::fs::read_to_string(markers).map_err(|_| "the marker file is unreadable")?;
    let markers = parse_markers(&text)?;
    let handle = db
        .cf_handle(TERM_CF)
        .ok_or_else(|| format!("column family {TERM_CF} is missing"))?;
    let mut scan = TermScan::default();
    for item in db.iterator_cf(&handle, IteratorMode::Start) {
        let (key, _) = item.map_err(|err| format!("read {TERM_CF}: {err}"))?;
        scan.add(&markers, &key);
    }
    Ok(scan.render(&markers))
}

/// Every regular file under `directory`, by path relative to it, sorted.
fn files(
    directory: &std::path::Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let mut entries = std::fs::read_dir(directory)
        .map_err(|_| "a store directory is unreadable")?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "a store directory is unreadable")?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "a store file name is not UTF-8")?;
        let kind = entry
            .file_type()
            .map_err(|_| "a store file is unreadable")?;
        let relative = format!("{prefix}{name}");
        if kind.is_dir() {
            files(&entry.path(), &format!("{relative}/"), out)?;
        } else if kind.is_file() {
            out.push((relative, entry.path()));
        } else {
            return Err(format!("{relative} is neither a file nor a directory"));
        }
    }
    Ok(())
}

fn raw_scan(directory: &std::path::Path, markers: &PathBuf) -> Result<String, String> {
    let text = std::fs::read_to_string(markers).map_err(|_| "the marker file is unreadable")?;
    let markers = parse_markers(&text)?;
    let decoder = Decoder::new()?;
    let mut paths = Vec::new();
    files(directory, "", &mut paths)?;
    let mut scan = RawScan::default();
    for (relative, path) in paths {
        let data = std::fs::read(&path).map_err(|_| format!("{relative} is unreadable"))?;
        let name = relative.rsplit('/').next().unwrap_or(&relative);
        scan.add(&decoder, &markers, name, &data);
    }
    Ok(scan.render())
}

fn run() -> Result<String, String> {
    let arguments = arguments()?;
    if arguments.command == Command::RawScan {
        return raw_scan(
            &arguments.db,
            arguments.markers.as_ref().ok_or("--markers is required")?,
        );
    }
    let (db, families) = open(&arguments)?;
    match arguments.command {
        Command::Inspect => inspect(&db),
        Command::Tokens => tokens(&db),
        Command::LeakScan => leak_scan(
            &db,
            &families,
            arguments.markers.as_ref().ok_or("--markers is required")?,
        ),
        Command::Terms => terms(
            &db,
            arguments.markers.as_ref().ok_or("--markers is required")?,
        ),
        Command::RawScan => Err("the raw scan does not open the store".into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(report) => {
            print!("{report}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("upgrade-store-inspector: {error}");
            ExitCode::FAILURE
        }
    }
}
