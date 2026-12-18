//! Billable's data on every Mac signed in to the same FeedHQ account
//! (FeedHQ docs/integrations/billable.md, "Data sync").
//!
//! The whole of Billable's data (every profile's database and the profile
//! list) is packed into one copy and kept in FeedHQ, numbered: version 1,
//! 2, 3... Each Mac remembers the version it last had (`data-sync.json`,
//! never copied). A Mac that changed nothing since then takes a newer copy
//! as it is; a Mac that changed something saves a new version made from
//! the one it had. FeedHQ refuses a save made from an older version, so
//! two Macs' changes are never merged: when both changed, the person picks
//! which to keep, and the other stays in a backup.
//!
//! What stays on each Mac and is never copied: sign-ins (`sign-ins.json`),
//! the phone connection (`phone-sync.json` in each profile folder), this
//! Mac's id (`device.json`), agents, texting, window preferences, and each
//! database's `phone_actions` (the phone's changes this Mac applied, which
//! belong to its own connection).
//!
//! Pure file and SQLite work, so it's tested here; the app does the HTTP
//! and the screens (app/src/services/datasync.rs).

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::profiles::{Profile, Profiles};

/// The copy's layout version (inside the gzip).
pub const FORMAT: u32 = 1;
const MAGIC: &[u8] = b"BILLABLE-DATA-1\n";
/// FeedHQ's limit for one copy, gzip included.
pub const MAX_PACKED_BYTES: usize = 4 * 1024 * 1024;
/// Unpacking stops past this, so a bad copy can't fill the disk.
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
/// Before-sync backups kept in each profile folder.
pub const BACKUPS_KEPT: usize = 10;
const BACKUP_PREFIX: &str = "billable-backup-before-sync-";

const DEVICE_FILE: &str = "device.json";
const STATE_FILE: &str = "data-sync.json";
const WORK_DIR: &str = ".data-sync";

/// Per-Mac rows left out of the copy and of its hash.
const LOCAL_TABLES: [&str; 1] = ["phone_actions"];
/// A database with rows in any of these holds the person's work.
const WORK_TABLES: [&str; 6] = ["clients", "projects", "time_entries", "invoices", "expenses", "commissions"];

// ---------- This Mac ----------

#[derive(Serialize, Deserialize)]
struct DeviceFile {
    id: String,
}

/// This Mac's id: made once, kept in `device.json`, never copied to another
/// Mac. FeedHQ tells Macs apart by it.
pub fn device_id(user_data: &Path) -> String {
    let path = user_data.join(DEVICE_FILE);
    if let Some(id) = fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<DeviceFile>(&s).ok()).map(|d| d.id).filter(|id| is_device_id(id)) {
        return id;
    }
    let id = random_uuid();
    let _ = fs::create_dir_all(user_data);
    let _ = fs::write(&path, serde_json::to_string_pretty(&DeviceFile { id: id.clone() }).unwrap_or_default());
    id
}

pub fn is_device_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn random_uuid() -> String {
    let mut b = [0u8; 16];
    if getrandom::fill(&mut b).is_err() {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0).to_le_bytes();
        b.copy_from_slice(&t[..16]);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

// ---------- Where this Mac is ----------

/// What this Mac last had from FeedHQ (`data-sync.json`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    /// The version this Mac's data was last the same as. 0: never synced.
    #[serde(default)]
    pub version: u32,
    /// The hash of that version.
    #[serde(default)]
    pub hash: Option<String>,
    /// When this Mac last matched FeedHQ.
    #[serde(default)]
    pub synced_at: Option<String>,
}

pub fn load_state(user_data: &Path) -> SyncState {
    fs::read_to_string(user_data.join(STATE_FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save_state(user_data: &Path, state: &SyncState) -> Result<()> {
    let path = user_data.join(STATE_FILE);
    let tmp = user_data.join(format!("{STATE_FILE}.tmp"));
    fs::write(&tmp, serde_json::to_string_pretty(state)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}

// ---------- What to do ----------

/// The newest copy in FeedHQ.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Remote {
    pub version: u32,
    pub hash: String,
    #[serde(default)]
    pub device_label: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub saved_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// In step.
    Nothing,
    /// The same data as FeedHQ's newest: just remember it.
    Adopt { version: u32, hash: String },
    /// Save this Mac's data as the version after `base`.
    Upload { base: u32 },
    /// Bring in the newest copy (this Mac changed nothing since its last).
    Download { version: u32 },
    /// Both sides changed. The person decides.
    Conflict { first_time: bool },
}

/// For a Mac set to keep a backup copy (FeedHQ's "Billable data: Backup
/// copy"): it never sends, so whatever it would have sent gives way to
/// FeedHQ's newest copy. Bringing that in keeps a backup of this Mac's data
/// first, as every download does. With nothing in FeedHQ, it waits.
pub fn for_backup(step: Step, remote: Option<&Remote>) -> Step {
    match (step, remote) {
        (Step::Upload { .. } | Step::Conflict { .. }, Some(r)) => Step::Download { version: r.version },
        (Step::Upload { .. } | Step::Conflict { .. }, None) => Step::Nothing,
        (step, _) => step,
    }
}

/// What this Mac should do, from where it was, its data now, and FeedHQ's
/// newest copy. Never merges, and never replaces data this Mac changed
/// without asking.
pub fn decide(state: &SyncState, local_hash: &str, remote: Option<&Remote>, blank: bool) -> Step {
    let Some(r) = remote else {
        // Nothing in FeedHQ yet (or it was cleared): this Mac's data is the first copy.
        return Step::Upload { base: 0 };
    };
    if r.hash == local_hash {
        return if state.version == r.version && state.hash.as_deref() == Some(local_hash) {
            Step::Nothing
        } else {
            Step::Adopt { version: r.version, hash: r.hash.clone() }
        };
    }
    let unchanged_here = state.version > 0 && state.hash.as_deref() == Some(local_hash);
    if state.version == r.version {
        return if unchanged_here { Step::Nothing } else { Step::Upload { base: r.version } };
    }
    if state.version == 0 {
        // A Mac that never synced: a fresh install takes the copy; one with
        // its own data asks.
        return if blank { Step::Download { version: r.version } } else { Step::Conflict { first_time: true } };
    }
    if unchanged_here {
        Step::Download { version: r.version }
    } else {
        Step::Conflict { first_time: false }
    }
}

// ---------- The hash ----------

/// SHA-256 of the data as it counts for syncing: each profile's name,
/// colour, picture and the rows of its database (in any order, per-Mac
/// tables left out). The same data always gives the same hash, whatever the
/// file looks like on disk.
pub fn data_hash(profiles: &Profiles) -> Result<String> {
    let mut list = profiles.list_profiles();
    list.sort_by(|a, b| a.id.cmp(&b.id));
    let mut h = Sha256::new();
    h.update(b"billable-data-hash-1\n");
    for p in &list {
        if !is_profile_id(&p.id) {
            continue;
        }
        let path = profiles.profile_db_path(&p.id);
        hash_profile(&mut h, p);
        if path.exists() {
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
                .with_context(|| format!("reading {}", path.display()))?;
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            hash_database(&mut h, &conn)?;
        }
    }
    Ok(hex(&h.finalize()))
}

fn hash_profile(h: &mut Sha256, p: &Profile) {
    let meta = serde_json::json!({ "id": p.id, "name": p.name, "color": p.color, "createdAt": p.created_at, "avatar": p.avatar });
    h.update(b"profile\n");
    h.update(meta.to_string().as_bytes());
    h.update(b"\n");
}

fn hash_database(h: &mut Sha256, conn: &Connection) -> Result<()> {
    let mut tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tables.retain(|t| !LOCAL_TABLES.contains(&t.as_str()));
    for table in tables {
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\"")))?;
        let cols = stmt.column_count();
        let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let mut rows: Vec<Vec<u8>> = Vec::new();
        let mut q = stmt.query([])?;
        while let Some(row) = q.next()? {
            let mut out = Vec::new();
            for i in 0..cols {
                encode_value(&mut out, row.get_ref(i)?);
            }
            rows.push(out);
        }
        rows.sort();
        h.update(format!("table {table} {}\n", names.join(",")).as_bytes());
        for r in rows {
            h.update((r.len() as u64).to_le_bytes());
            h.update(&r);
        }
    }
    Ok(())
}

fn encode_value(out: &mut Vec<u8>, v: ValueRef<'_>) {
    match v {
        ValueRef::Null => out.push(0),
        ValueRef::Integer(i) => {
            out.push(1);
            out.extend_from_slice(&i.to_le_bytes());
        }
        ValueRef::Real(f) => {
            out.push(2);
            out.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        ValueRef::Text(t) | ValueRef::Blob(t) => {
            out.push(if matches!(v, ValueRef::Text(_)) { 3 } else { 4 });
            out.extend_from_slice(&(t.len() as u64).to_le_bytes());
            out.extend_from_slice(t);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn is_profile_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// ---------- Is there anything here? ----------

/// True for a Mac with nothing of the person's in Billable yet (one profile,
/// no clients, jobs, time, invoices, expenses, commissions or business
/// name): bringing in a copy there loses nothing.
pub fn is_blank(profiles: &Profiles) -> bool {
    let list = profiles.list_profiles();
    if list.len() > 1 {
        return false;
    }
    list.iter().all(|p| {
        let path = profiles.profile_db_path(&p.id);
        if !path.exists() {
            return true;
        }
        let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY) else { return false };
        let empty = WORK_TABLES.iter().all(|t| {
            conn.query_row(&format!("SELECT EXISTS (SELECT 1 FROM {t})"), [], |r| r.get::<_, i64>(0)).map(|n| n == 0).unwrap_or(true)
        });
        let named = conn
            .query_row("SELECT COALESCE(TRIM(value), '') FROM settings WHERE key = 'business_name'", [], |r| r.get::<_, String>(0))
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        empty && !named
    })
}

// ---------- Packing ----------

#[derive(Serialize, Deserialize)]
struct Manifest {
    format: u32,
    hash: String,
    profiles: Vec<Profile>,
    /// One per database, in the order their bytes follow.
    files: Vec<FileEntry>,
}

#[derive(Serialize, Deserialize)]
struct FileEntry {
    profile: String,
    size: u64,
}

/// A copy ready to save.
pub struct Packed {
    pub gzip: Vec<u8>,
    pub hash: String,
}

/// Pack every profile: a consistent copy of each database (made with
/// VACUUM INTO, so it's safe while Billable is writing), the profile list,
/// and the hash of exactly that data.
pub fn pack(profiles: &Profiles) -> Result<Packed> {
    let work = work_dir(profiles)?;
    let mut list = profiles.list_profiles();
    list.retain(|p| is_profile_id(&p.id));
    list.sort_by(|a, b| a.id.cmp(&b.id));
    let mut h = Sha256::new();
    h.update(b"billable-data-hash-1\n");
    let mut files = Vec::new();
    let mut blobs = Vec::new();
    for p in &list {
        hash_profile(&mut h, p);
        let source = profiles.profile_db_path(&p.id);
        if !source.exists() {
            continue;
        }
        let copy = work.join(format!("pack-{}.db", p.id));
        let _ = fs::remove_file(&copy);
        {
            let conn = Connection::open(&source).with_context(|| format!("opening {}", source.display()))?;
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            let quoted = copy.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{quoted}'"))?;
        }
        {
            let conn = Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            hash_database(&mut h, &conn)?;
        }
        let bytes = fs::read(&copy)?;
        let _ = fs::remove_file(&copy);
        files.push(FileEntry { profile: p.id.clone(), size: bytes.len() as u64 });
        blobs.push(bytes);
    }
    let hash = hex(&h.finalize());
    let manifest = serde_json::to_vec(&Manifest { format: FORMAT, hash: hash.clone(), profiles: list, files })?;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    gz.write_all(MAGIC)?;
    gz.write_all(&(manifest.len() as u64).to_le_bytes())?;
    gz.write_all(&manifest)?;
    for b in &blobs {
        gz.write_all(b)?;
    }
    Ok(Packed { gzip: gz.finish()?, hash })
}

/// A copy read back and checked, its databases waiting in the work folder.
pub struct Unpacked {
    pub hash: String,
    pub profiles: Vec<Profile>,
    /// (profile id, checked database file in the work folder)
    pub databases: Vec<(String, PathBuf)>,
}

/// Read a copy and check every part: the layout, the profile ids, that each
/// database opens and passes SQLite's integrity check, and that the data
/// hashes to what the copy says. Nothing in the data folder is touched.
pub fn unpack(profiles: &Profiles, gzip: &[u8]) -> Result<Unpacked> {
    let work = work_dir(profiles)?;
    let mut r = flate2::read::GzDecoder::new(gzip).take(MAX_UNPACKED_BYTES);
    let mut magic = vec![0u8; MAGIC.len()];
    r.read_exact(&mut magic).map_err(|_| anyhow!("That isn't a Billable data copy."))?;
    if magic != MAGIC {
        bail!("That isn't a Billable data copy.");
    }
    let mut len = [0u8; 8];
    r.read_exact(&mut len)?;
    let len = u64::from_le_bytes(len);
    if len > 64 * 1024 * 1024 {
        bail!("That Billable data copy is damaged.");
    }
    let mut manifest = vec![0u8; len as usize];
    r.read_exact(&mut manifest)?;
    let manifest: Manifest = serde_json::from_slice(&manifest).map_err(|_| anyhow!("That Billable data copy is damaged."))?;
    if manifest.format != FORMAT {
        bail!("That copy is from a newer Billable. Update Billable on this computer first.");
    }
    if manifest.profiles.is_empty() || manifest.profiles.iter().any(|p| !is_profile_id(&p.id)) {
        bail!("That Billable data copy is damaged.");
    }
    let mut ids: Vec<&str> = manifest.profiles.iter().map(|p| p.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    if ids.len() != manifest.profiles.len() || manifest.files.iter().any(|f| !ids.contains(&f.profile.as_str())) {
        bail!("That Billable data copy is damaged.");
    }

    let mut h = Sha256::new();
    h.update(b"billable-data-hash-1\n");
    let mut databases = Vec::new();
    let mut sorted = manifest.profiles.clone();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    // Files come in profile order (pack writes them so).
    let mut files = manifest.files.iter();
    let mut next = files.next();
    for p in &sorted {
        hash_profile(&mut h, p);
        let Some(f) = next.filter(|f| f.profile == p.id) else { continue };
        let path = work.join(format!("in-{}.db", p.id));
        let _ = fs::remove_file(&path);
        let mut out = fs::File::create(&path)?;
        let copied = std::io::copy(&mut (&mut r).take(f.size), &mut out)?;
        if copied != f.size {
            bail!("That Billable data copy is cut short.");
        }
        drop(out);
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|_| anyhow!("A database in that copy won't open."))?;
        let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(|_| anyhow!("A database in that copy won't open."))?;
        if check != "ok" {
            bail!("A database in that copy is damaged.");
        }
        let has_entries: bool = conn
            .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'time_entries')", [], |r| r.get(0))
            .unwrap_or(false);
        if !has_entries {
            bail!("A database in that copy isn't Billable's.");
        }
        hash_database(&mut h, &conn)?;
        databases.push((p.id.clone(), path));
        next = files.next();
    }
    if next.is_some() {
        bail!("That Billable data copy is damaged.");
    }
    let hash = hex(&h.finalize());
    if hash != manifest.hash {
        bail!("That Billable data copy doesn't match its own check.");
    }
    Ok(Unpacked { hash, profiles: manifest.profiles, databases })
}

/// What [`apply`] did.
#[derive(Debug, Default)]
pub struct Applied {
    /// The backup made of each profile's database before it was replaced.
    pub backups: Vec<PathBuf>,
}

/// Bring a checked copy in. Every database that will be replaced is backed
/// up first (`billable-backup-before-sync-<time>.db` in its folder); if any
/// backup fails, nothing is replaced. Each database then keeps this Mac's own
/// `phone_actions`, and the profile list becomes the copy's, keeping this
/// Mac's choice of open profile where it still exists. Profiles the copy
/// doesn't have leave the list but keep their folders.
///
/// The app closes the open database before calling this and opens it again
/// after.
pub fn apply(profiles: &Profiles, unpacked: Unpacked, stamp: &str) -> Result<Applied> {
    let stamp: String = stamp.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).take(24).collect();
    let mut applied = Applied::default();
    // 1. Back up everything first.
    let mut plans = Vec::new();
    for (id, incoming) in &unpacked.databases {
        let target = profiles.profile_db_path(id);
        let backup = if target.exists() {
            let file = profiles.profile_dir(id).join(format!("{BACKUP_PREFIX}{stamp}.db"));
            let _ = fs::remove_file(&file);
            let conn = Connection::open(&target)?;
            conn.busy_timeout(std::time::Duration::from_secs(5))?;
            let quoted = file.to_string_lossy().replace('\'', "''");
            conn.execute_batch(&format!("VACUUM INTO '{quoted}'")).with_context(|| "Couldn't back up this computer's data first, so nothing was replaced.")?;
            applied.backups.push(file.clone());
            Some(file)
        } else {
            None
        };
        plans.push((id.clone(), incoming.clone(), target, backup));
    }
    // 2. Keep this Mac's phone_actions in each incoming file.
    for (_, incoming, _, backup) in &plans {
        let conn = Connection::open(incoming)?;
        if let Some(backup) = backup {
            carry_local_tables(&conn, backup)?;
        } else {
            for t in LOCAL_TABLES {
                if table_exists(&conn, "main", t) {
                    conn.execute_batch(&format!("DELETE FROM main.{t}"))?;
                }
            }
        }
        conn.execute_batch("PRAGMA journal_mode = DELETE")?;
    }
    // 3. Swap the files in.
    for (id, incoming, target, _) in &plans {
        fs::create_dir_all(profiles.profile_dir(id))?;
        let staged = target.with_extension("db.incoming");
        fs::copy(incoming, &staged)?;
        for ext in ["-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{ext}", target.display()));
        }
        replace_file(&staged, target)?;
        let _ = fs::remove_file(incoming);
        prune_backups(&profiles.profile_dir(id));
    }
    // 4. The profile list.
    profiles.replace_profiles(unpacked.profiles)?;
    Ok(applied)
}

/// Move `from` over `to`. Windows refuses while anything else has `to`
/// open, and its virus scanner or search indexer can hold a just-closed
/// database for a moment, so it tries again for a few seconds before
/// giving up. (A Mac replaces the file straight away.)
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if cfg!(windows) && tries < 30 && e.kind() == std::io::ErrorKind::PermissionDenied => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                let _ = fs::remove_file(from);
                return Err(e).with_context(|| format!("replacing {}", to.display()));
            }
        }
    }
}

fn table_exists(conn: &Connection, schema: &str, table: &str) -> bool {
    conn.query_row(&format!("SELECT EXISTS (SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?)"), [table], |r| r.get(0)).unwrap_or(false)
}

fn columns(conn: &Connection, schema: &str, table: &str) -> Vec<String> {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA {schema}.table_info({table})")) else { return Vec::new() };
    stmt.query_map([], |r| r.get::<_, String>(1)).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

fn carry_local_tables(conn: &Connection, from: &Path) -> Result<()> {
    let quoted = from.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("ATTACH DATABASE '{quoted}' AS here"))?;
    let result = (|| -> Result<()> {
        for t in LOCAL_TABLES {
            if !table_exists(conn, "main", t) {
                continue;
            }
            conn.execute_batch(&format!("DELETE FROM main.{t}"))?;
            if !table_exists(conn, "here", t) {
                continue;
            }
            let ours = columns(conn, "here", t);
            let shared: Vec<String> = columns(conn, "main", t).into_iter().filter(|c| ours.contains(c)).map(|c| format!("\"{}\"", c.replace('"', "\"\""))).collect();
            if shared.is_empty() {
                continue;
            }
            let list = shared.join(", ");
            conn.execute_batch(&format!("INSERT INTO main.{t} ({list}) SELECT {list} FROM here.{t}"))?;
        }
        Ok(())
    })();
    conn.execute_batch("DETACH DATABASE here")?;
    result
}

/// Keep the newest [`BACKUPS_KEPT`] before-sync backups in a profile folder.
fn prune_backups(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(BACKUP_PREFIX) && n.ends_with(".db")))
        .collect();
    backups.sort();
    while backups.len() > BACKUPS_KEPT {
        let _ = fs::remove_file(backups.remove(0));
    }
}

fn work_dir(profiles: &Profiles) -> Result<PathBuf> {
    let dir = profiles.user_data_dir().join(WORK_DIR);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests;
