/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! `upgrade-store-inspector [tokens | leak-scan --markers <file>] --db <rocksdb directory>
//! --scratch <empty directory>`
//!
//! Opens a stopped store read-only. Without a subcommand it prints field 152 of every account
//! (presence, length, first byte) and every Principal/document-0 blob link, in the format of
//! `render`. `tokens` prints the grant ids of every account's token record (field 153), in the
//! format of `render_tokens`. `leak-scan` walks every column family's keys and values, decodes
//! the server's value encodings and counts the markers of the marker file by label, in the
//! format of `Scan::render`. RocksDB's info log goes to the scratch directory, so the store's
//! own files are left as they were.

use rocksdb::{DB, IteratorMode, Options};
use std::{path::PathBuf, process::ExitCode};
use upgrade_store_inspector::{
    BLOB_LINK_CF, PROPERTY_CF,
    leak::{Decoder, Scan, parse_markers},
    manifest, principal_link, render,
    tokens::{TokenGrants, render_tokens, token_record_account, token_record_grants},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Command {
    Inspect,
    Tokens,
    LeakScan,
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
            "--markers" if command == Command::LeakScan => markers = Some(PathBuf::from(value)),
            _ => return Err("unknown flag".into()),
        }
    }
    let db = db.ok_or("--db is required")?;
    let scratch = scratch.ok_or("--scratch is required")?;
    if command == Command::LeakScan && markers.is_none() {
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

fn run() -> Result<String, String> {
    let arguments = arguments()?;
    let (db, families) = open(&arguments)?;
    match arguments.command {
        Command::Inspect => inspect(&db),
        Command::Tokens => tokens(&db),
        Command::LeakScan => leak_scan(
            &db,
            &families,
            arguments.markers.as_ref().ok_or("--markers is required")?,
        ),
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
