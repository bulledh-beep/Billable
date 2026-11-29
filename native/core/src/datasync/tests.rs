use std::fs;
use std::path::PathBuf;

use super::*;
use crate::{Clock, Db};

fn mac(name: &str) -> (PathBuf, Profiles) {
    let dir = std::env::temp_dir().join(format!("billable-datasync-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let profiles = Profiles::new(dir.clone(), Clock::system());
    profiles.migrate_legacy_if_needed().unwrap();
    // A fresh install opens its database once at start-up.
    Db::open_profile(&profiles, "default", Clock::system()).unwrap();
    (dir, profiles)
}

fn db(profiles: &Profiles, id: &str) -> Db {
    Db::open_profile(profiles, id, Clock::system()).unwrap()
}

fn add_work(profiles: &Profiles, id: &str, client: &str) {
    let db = db(profiles, id);
    let c = db.connection();
    c.execute("INSERT INTO clients (name, email, address) VALUES (?, 'hello@example.com', '1 Main St')", [client]).unwrap();
    let client_id = c.last_insert_rowid();
    c.execute("INSERT INTO projects (client_id, name, rate) VALUES (?, 'Photo Campaign', 65)", [client_id]).unwrap();
    let project_id = c.last_insert_rowid();
    c.execute(
        "INSERT INTO time_entries (project_id, description, start_time, end_time, duration_minutes) VALUES (?, 'Shoot', '2026-11-28T09:00:00.000Z', '2026-11-28T11:30:00.000Z', 150)",
        [project_id],
    )
    .unwrap();
}

fn count(profiles: &Profiles, id: &str, table: &str) -> i64 {
    db(profiles, id).connection().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
}

fn phone_action(profiles: &Profiles, id: &str, action: &str) {
    db(profiles, id)
        .connection()
        .execute("INSERT INTO phone_actions (id, kind, status, applied_at) VALUES (?, 'timer.stop', 'applied', '2026-11-28T12:00:00Z')", [action])
        .unwrap();
}

fn state(version: u32, hash: &str) -> SyncState {
    SyncState { version, hash: Some(hash.into()), synced_at: None }
}

fn remote(version: u32, hash: &str) -> Remote {
    Remote { version, hash: hash.into(), device_label: Some("Studio".into()), device_id: None, saved_at: None }
}

#[test]
fn decides_without_ever_overwriting_changes() {
    let fresh = SyncState::default();
    // Nothing in FeedHQ: this Mac's data goes up first.
    assert_eq!(decide(&fresh, "a", None, false), Step::Upload { base: 0 });
    assert_eq!(decide(&state(3, "a"), "a", None, false), Step::Upload { base: 0 });
    // In step.
    assert_eq!(decide(&state(3, "a"), "a", Some(&remote(3, "a")), false), Step::Nothing);
    // The same data, arrived some other way: just remember it.
    assert_eq!(decide(&fresh, "a", Some(&remote(3, "a")), false), Step::Adopt { version: 3, hash: "a".into() });
    assert_eq!(decide(&state(2, "b"), "a", Some(&remote(3, "a")), false), Step::Adopt { version: 3, hash: "a".into() });
    // Changed here only: save the next version.
    assert_eq!(decide(&state(3, "a"), "b", Some(&remote(3, "a")), false), Step::Upload { base: 3 });
    // Changed elsewhere only: bring it in.
    assert_eq!(decide(&state(3, "a"), "a", Some(&remote(4, "c")), false), Step::Download { version: 4 });
    // Changed on both: ask.
    assert_eq!(decide(&state(3, "a"), "b", Some(&remote(4, "c")), false), Step::Conflict { first_time: false });
    // A new Mac: a fresh install takes the copy, one with its own data asks.
    assert_eq!(decide(&fresh, "z", Some(&remote(4, "c")), true), Step::Download { version: 4 });
    assert_eq!(decide(&fresh, "z", Some(&remote(4, "c")), false), Step::Conflict { first_time: true });
}

#[test]
fn each_mac_keeps_one_id_of_its_own() {
    let (dir, _) = mac("device");
    let id = device_id(&dir);
    assert!(is_device_id(&id), "{id}");
    assert_eq!(id.len(), 36);
    assert_eq!(device_id(&dir), id);
    let (other, _) = mac("device-other");
    assert_ne!(device_id(&other), id);
    // A damaged file gets a new id rather than an empty one.
    fs::write(dir.join("device.json"), "{\"id\": \"bad id!\"}").unwrap();
    assert!(is_device_id(&device_id(&dir)));
    assert!(!is_device_id("short") && !is_device_id("../../etc") && !is_device_id(&"a".repeat(65)));
}

#[test]
fn state_survives_a_restart() {
    let (dir, _) = mac("state");
    assert_eq!(load_state(&dir), SyncState::default());
    let s = SyncState { version: 7, hash: Some("f".repeat(64)), synced_at: Some("2026-11-29T03:00:00Z".into()) };
    save_state(&dir, &s).unwrap();
    assert_eq!(load_state(&dir), s);
}

#[test]
fn a_new_mac_gets_everything() {
    let (_, studio) = mac("everything-studio");
    add_work(&studio, "default", "Cool Aid");
    let second = studio.create_profile("Hayden", Some("#3366FF")).unwrap();
    add_work(&studio, &second.id, "Fizzz");
    studio.rename_profile("default", "Todd").unwrap();

    let (_, laptop) = mac("everything-laptop");
    assert!(is_blank(&laptop));
    assert!(!is_blank(&studio));

    let packed = pack(&studio).unwrap();
    assert_eq!(packed.hash, data_hash(&studio).unwrap());
    assert!(packed.gzip.len() < MAX_PACKED_BYTES);
    assert_eq!(&packed.gzip[..2], &[0x1f, 0x8b]);

    let unpacked = unpack(&laptop, &packed.gzip).unwrap();
    assert_eq!(unpacked.hash, packed.hash);
    let applied = apply(&laptop, unpacked, "2026-11-29T03-00-00").unwrap();
    assert_eq!(applied.backups.len(), 1, "the fresh install's database is backed up too");

    assert_eq!(data_hash(&laptop).unwrap(), packed.hash);
    let names: Vec<String> = laptop.list_profiles().into_iter().map(|p| p.name).collect();
    assert_eq!(names, vec!["Todd".to_string(), "Hayden".to_string()]);
    assert_eq!(laptop.get_active_profile_id(), "default");
    assert_eq!(count(&laptop, &second.id, "time_entries"), 1);
    // Client emails and addresses come across too: it's the whole of Billable.
    let email: String = db(&laptop, "default").connection().query_row("SELECT email FROM clients", [], |r| r.get(0)).unwrap();
    assert_eq!(email, "hello@example.com");
    // The copy opens as an ordinary profile database.
    assert_eq!(db(&laptop, "default").get_settings().unwrap().text("invoice_prefix"), "INV-");
}

#[test]
fn the_same_data_hashes_the_same_however_it_is_stored() {
    let (_, a) = mac("hash-a");
    add_work(&a, "default", "Cool Aid");
    let before = data_hash(&a).unwrap();
    // Rewriting the file changes its bytes, not its data.
    db(&a, "default").connection().execute_batch("VACUUM").unwrap();
    assert_eq!(data_hash(&a).unwrap(), before);
    // The phone's per-Mac log doesn't count.
    phone_action(&a, "default", "6f1c3a7d-0000-4000-8000-000000000001");
    assert_eq!(data_hash(&a).unwrap(), before);
    // A real change does.
    db(&a, "default").connection().execute("UPDATE time_entries SET duration_minutes = 151", []).unwrap();
    assert_ne!(data_hash(&a).unwrap(), before);
    // So does a renamed profile, but not which profile is open.
    let after = data_hash(&a).unwrap();
    let other = a.create_profile("Other", None).unwrap();
    let with_other = data_hash(&a).unwrap();
    assert_ne!(with_other, after);
    a.set_active_profile_id(&other.id).unwrap();
    assert_eq!(data_hash(&a).unwrap(), with_other);
}

#[test]
fn bringing_a_copy_in_keeps_a_backup_and_this_macs_phone_log() {
    let (_, studio) = mac("keep-studio");
    add_work(&studio, "default", "Cool Aid");
    phone_action(&studio, "default", "studio-action");
    let (_, laptop) = mac("keep-laptop");
    add_work(&laptop, "default", "Laptop Client");
    phone_action(&laptop, "default", "laptop-action");
    let laptop_hash = data_hash(&laptop).unwrap();

    let packed = pack(&studio).unwrap();
    let applied = apply(&laptop, unpack(&laptop, &packed.gzip).unwrap(), "2026-11-29T03-10-00").unwrap();

    // The data is the studio's...
    let client: String = db(&laptop, "default").connection().query_row("SELECT name FROM clients", [], |r| r.get(0)).unwrap();
    assert_eq!(client, "Cool Aid");
    // ...the phone log is still the laptop's own...
    let actions: Vec<String> = db(&laptop, "default")
        .connection()
        .prepare("SELECT id FROM phone_actions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(actions, vec!["laptop-action".to_string()]);
    // ...and the laptop's data before is in the backup, whole.
    let backup = &applied.backups[0];
    assert!(backup.file_name().unwrap().to_string_lossy().starts_with("billable-backup-before-sync-"));
    let old = rusqlite::Connection::open(backup).unwrap();
    let old_client: String = old.query_row("SELECT name FROM clients", [], |r| r.get(0)).unwrap();
    assert_eq!(old_client, "Laptop Client");
    assert_ne!(laptop_hash, data_hash(&laptop).unwrap());
}

#[test]
fn only_the_newest_backups_are_kept() {
    let (_, studio) = mac("prune-studio");
    add_work(&studio, "default", "Cool Aid");
    let packed = pack(&studio).unwrap();
    let (_, laptop) = mac("prune-laptop");
    for i in 0..13 {
        apply(&laptop, unpack(&laptop, &packed.gzip).unwrap(), &format!("2026-11-29T03-{i:02}-00")).unwrap();
    }
    let backups: Vec<String> = fs::read_dir(laptop.profile_dir("default"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("billable-backup-before-sync-"))
        .collect();
    assert_eq!(backups.len(), BACKUPS_KEPT);
    assert!(!backups.iter().any(|n| n.contains("03-00-00") || n.contains("03-02-00")));
    assert!(backups.iter().any(|n| n.contains("03-12-00")));
}

#[test]
fn a_live_database_packs_what_it_has_written() {
    let (_, studio) = mac("live");
    // Billable holds its database open in WAL mode while syncing.
    let open = db(&studio, "default");
    open.connection().execute("INSERT INTO clients (name) VALUES ('Written just now')", []).unwrap();
    let packed = pack(&studio).unwrap();
    assert_eq!(packed.hash, data_hash(&studio).unwrap());
    let (_, laptop) = mac("live-laptop");
    apply(&laptop, unpack(&laptop, &packed.gzip).unwrap(), "x").unwrap();
    assert_eq!(count(&laptop, "default", "clients"), 1);
    drop(open);
}

#[test]
fn a_bad_copy_changes_nothing() {
    let (_, studio) = mac("bad-studio");
    add_work(&studio, "default", "Cool Aid");
    let (_, laptop) = mac("bad-laptop");
    add_work(&laptop, "default", "Mine");
    let before = data_hash(&laptop).unwrap();

    assert!(unpack(&laptop, b"not gzip at all").is_err());
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(b"SQLite format 3\0 something else").unwrap();
    assert!(unpack(&laptop, &gz.finish().unwrap()).is_err());

    // A copy whose data doesn't match its hash.
    let packed = pack(&studio).unwrap();
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(&packed.gzip[..]).read_to_end(&mut raw).unwrap();
    let at = raw.windows(64).position(|w| w == packed.hash.as_bytes()).unwrap();
    let mut swapped = raw.clone();
    swapped[at..at + 64].copy_from_slice("0".repeat(64).as_bytes());
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&swapped).unwrap();
    let err = unpack(&laptop, &gz.finish().unwrap()).err().unwrap().to_string();
    assert!(err.contains("doesn't match"), "{err}");

    // A profile id that would point outside the data folder.
    let manifest_at = MAGIC.len() + 8;
    let len = u64::from_le_bytes(raw[MAGIC.len()..manifest_at].try_into().unwrap()) as usize;
    let manifest = String::from_utf8(raw[manifest_at..manifest_at + len].to_vec()).unwrap();
    let evil = manifest.replace("\"id\":\"default\"", "\"id\":\"../../evil\"").replace("\"profile\":\"default\"", "\"profile\":\"../../evil\"");
    let mut rebuilt = Vec::new();
    rebuilt.extend_from_slice(MAGIC);
    rebuilt.extend_from_slice(&(evil.len() as u64).to_le_bytes());
    rebuilt.extend_from_slice(evil.as_bytes());
    rebuilt.extend_from_slice(&raw[manifest_at + len..]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&rebuilt).unwrap();
    assert!(unpack(&laptop, &gz.finish().unwrap()).is_err());

    // A copy cut short.
    let cut = &packed.gzip[..packed.gzip.len() / 2];
    assert!(unpack(&laptop, cut).is_err());

    assert_eq!(data_hash(&laptop).unwrap(), before);
    assert_eq!(count(&laptop, "default", "clients"), 1);
}

#[test]
fn blank_means_nothing_of_the_persons_yet() {
    let (_, a) = mac("blank-a");
    assert!(is_blank(&a));
    db(&a, "default").connection().execute("UPDATE settings SET value = 'Bulled Media' WHERE key = 'business_name'", []).unwrap();
    assert!(!is_blank(&a));
    let (_, b) = mac("blank-b");
    db(&b, "default").connection().execute("INSERT INTO clients (name) VALUES ('One')", []).unwrap();
    assert!(!is_blank(&b));
    let (_, c) = mac("blank-c");
    c.create_profile("Second", None).unwrap();
    assert!(!is_blank(&c));
}

#[test]
fn a_backup_mac_never_sends() {
    let r = Remote { version: 7, hash: "f".repeat(64), device_label: None, device_id: None, saved_at: None };
    assert_eq!(for_backup(Step::Upload { base: 7 }, Some(&r)), Step::Download { version: 7 });
    assert_eq!(for_backup(Step::Conflict { first_time: false }, Some(&r)), Step::Download { version: 7 });
    assert_eq!(for_backup(Step::Upload { base: 0 }, None), Step::Nothing);
    assert_eq!(for_backup(Step::Download { version: 7 }, Some(&r)), Step::Download { version: 7 });
    assert_eq!(for_backup(Step::Nothing, Some(&r)), Step::Nothing);
}
