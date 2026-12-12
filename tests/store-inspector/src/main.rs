/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

//! `upgrade-store-inspector --db <rocksdb directory> --scratch <empty directory>`
//!
//! Opens a stopped store read-only and prints field 152 of every account (presence, length,
//! first byte) and every Principal/document-0 blob link, in the format of `render`. RocksDB's
//! info log goes to the scratch directory, so the store's own files are left as they were.

use rocksdb::{DB, IteratorMode, Options};
use std::{path::PathBuf, process::ExitCode};
use upgrade_store_inspector::{BLOB_LINK_CF, PROPERTY_CF, manifest, principal_link, render};

fn arguments() -> Result<(PathBuf, PathBuf), String> {
    let mut args = std::env::args().skip(1);
    let (mut db, mut scratch) = (None, None);
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("a flag lacks its value")?;
        match flag.as_str() {
            "--db" => db = Some(PathBuf::from(value)),
            "--scratch" => scratch = Some(PathBuf::from(value)),
            _ => return Err("unknown flag".into()),
        }
    }
    let db = db.ok_or("--db is required")?;
    let scratch = scratch.ok_or("--scratch is required")?;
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
    Ok((db, scratch))
}

fn inspect() -> Result<String, String> {
    let (path, scratch) = arguments()?;
    let mut options = Options::default();
    options.set_db_log_dir(&scratch);
    let families = DB::list_cf(&options, &path).map_err(|err| format!("list: {err}"))?;
    for wanted in [PROPERTY_CF, BLOB_LINK_CF] {
        if !families.iter().any(|family| family == wanted) {
            return Err(format!("column family {wanted} is missing"));
        }
    }
    let db = DB::open_cf_for_read_only(&options, &path, &families, false)
        .map_err(|err| format!("open: {err}"))?;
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

fn main() -> ExitCode {
    match inspect() {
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
