//! Saved logins for errands (PROTOCOL.md, "Vault"; FeedHQ docs/vault.md).
//!
//! The person adds a login in FeedHQ (Settings → Logins). Their browser seals
//! it to this Mac's public key (P-256 ECDH, HKDF-SHA256, AES-256-GCM) before
//! it leaves the page, so FeedHQ only ever holds a blob it can't open, and
//! only until this Mac has picked it up (`POST /api/vault/mac`, Bearer bhq_).
//!
//! At rest the sealed blobs stay sealed in `vault.json` (0600). The Mac's
//! private key is itself kept under AES-256-GCM, with a key made from two
//! halves: one in Billable's private sign-ins file, one that FeedHQ hands
//! this Mac on each check-in and that is never written to disk here. A copy
//! of the disk, a backup, or another Mac's data copy can't open the vault on
//! its own; neither can FeedHQ.
//!
//! A chat with Chrome on gets one tool, `vault_sign_in`. Billable (not the
//! model) checks that Chrome's front tab is on https and on a site the login
//! was saved for, that the focused box is a username or a password box
//! (macOS accessibility), and only then types the value with the keyboard.
//! The tool's answer never holds the value. Every use, filled or refused, is
//! logged and reported to FeedHQ. If a saved value ever turns up in a chat's
//! text or a tool's output (the page read back, say), it is replaced before
//! it's saved or shown, and the use is reported as `seen`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use aes_gcm::{
    aead::{Aead, KeyInit, Payload},
    Aes256Gcm, Nonce,
};
use base64::Engine as _;
use hkdf::Hkdf;
use p256::{elliptic_curve::sec1::ToEncodedPoint, PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use zeroize::{Zeroize, Zeroizing};

use crate::secrets::SecretStore;

/// Tool names on the `billable` server start with this.
pub const PREFIX: &str = "vault_";
pub const TOOL: &str = "vault_sign_in";
/// What a saved value is replaced with if it shows up in a chat.
pub const REDACTED: &str = "[saved login removed]";
/// How often the Mac checks in while connected.
const SYNC_EVERY: Duration = Duration::from_secs(60);
/// A value filled in a chat is watched for this long.
const WATCH_FOR: Duration = Duration::from_secs(3 * 60 * 60);
/// Values shorter than this aren't watched for (they'd match ordinary words).
const MIN_WATCH_LEN: usize = 4;
const SEAL_INFO: &str = "feedhq-vault-v1 ";
const REST_INFO: &[u8] = b"billable-vault-at-rest-v1";
const SECRET_AAD: &[u8] = b"billable-vault-secret";
const MAX_USES_KEPT: usize = 200;

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s.trim().trim_end_matches('=')).map_err(|_| "Not base64url.".to_string())
}

/// Key material from the system's generator, or nothing (never a weak fallback).
fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|_| "The system's random generator isn't available.".to_string())?;
    Ok(b)
}

// ---------- Sealing (shared with FeedHQ's browser code, src/lib/vault/seal.ts) ----------

/// A login as the person's browser sealed it to this Mac.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Sealed {
    pub v: u32,
    /// The browser's one-time P-256 public key, uncompressed SEC1 (65 bytes).
    pub epk: String,
    pub iv: String,
    pub ct: String,
}

/// What's inside a sealed login.
#[derive(Deserialize, Serialize)]
pub struct Plain {
    #[serde(default)]
    pub u: String,
    #[serde(default)]
    pub p: String,
}

impl Drop for Plain {
    fn drop(&mut self) {
        self.u.zeroize();
        self.p.zeroize();
    }
}

fn seal_key(shared: &[u8], epk: &[u8], mac_pub: &[u8], id: &str) -> Result<Aes256Gcm, String> {
    let salt = [epk, mac_pub].concat();
    let mut okm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(Some(&salt), shared).expand(format!("{SEAL_INFO}{id}").as_bytes(), okm.as_mut()).map_err(|_| "Couldn't make the key.".to_string())?;
    Aes256Gcm::new_from_slice(okm.as_ref()).map_err(|_| "Couldn't make the key.".to_string())
}

/// Seal a login to a public key, the way FeedHQ's page does (for tests, and
/// the same rules written once more on this side).
pub fn seal(mac_pub: &[u8], id: &str, plain: &Plain) -> Result<Sealed, String> {
    let peer = PublicKey::from_sec1_bytes(mac_pub).map_err(|_| "That isn't a P-256 public key.".to_string())?;
    let eph = new_secret()?;
    let epk = eph.public_key().to_encoded_point(false).as_bytes().to_vec();
    let shared = p256::ecdh::diffie_hellman(eph.to_nonzero_scalar(), peer.as_affine());
    let cipher = seal_key(shared.raw_secret_bytes().as_slice(), &epk, mac_pub, id)?;
    let iv = random::<12>()?;
    let msg = Zeroizing::new(serde_json::to_vec(plain).map_err(|e| e.to_string())?);
    let ct = cipher.encrypt(Nonce::from_slice(&iv), Payload { msg: &msg, aad: id.as_bytes() }).map_err(|_| "Couldn't seal it.".to_string())?;
    Ok(Sealed { v: 1, epk: b64(&epk), iv: b64(&iv), ct: b64(&ct) })
}

/// Open a sealed login with this Mac's key. `id` is the login's id, bound in
/// so a blob can't be moved onto another login.
pub fn open(secret: &SecretKey, id: &str, sealed: &Sealed) -> Result<Plain, String> {
    if sealed.v != 1 {
        return Err("This login was sealed by a newer FeedHQ.".into());
    }
    let epk = unb64(&sealed.epk)?;
    let peer = PublicKey::from_sec1_bytes(&epk).map_err(|_| "The login's key is broken.".to_string())?;
    let mac_pub = secret.public_key().to_encoded_point(false).as_bytes().to_vec();
    let shared = p256::ecdh::diffie_hellman(secret.to_nonzero_scalar(), peer.as_affine());
    let cipher = seal_key(shared.raw_secret_bytes().as_slice(), &epk, &mac_pub, id)?;
    let iv = unb64(&sealed.iv)?;
    if iv.len() != 12 {
        return Err("The login is broken.".into());
    }
    let ct = unb64(&sealed.ct)?;
    let msg = Zeroizing::new(cipher.decrypt(Nonce::from_slice(&iv), Payload { msg: &ct, aad: id.as_bytes() }).map_err(|_| "This login was sealed for another key.".to_string())?);
    serde_json::from_slice(&msg).map_err(|_| "The login is broken.".to_string())
}

fn new_secret() -> Result<SecretKey, String> {
    for _ in 0..8 {
        let bytes = Zeroizing::new(random::<32>()?);
        if let Ok(k) = SecretKey::from_slice(bytes.as_ref()) {
            return Ok(k);
        }
    }
    Err("Couldn't make a key.".into())
}

pub fn public_key_b64(secret: &SecretKey) -> String {
    b64(secret.public_key().to_encoded_point(false).as_bytes())
}

// ---------- At rest ----------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Boxed {
    pub iv: String,
    pub ct: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Login {
    pub id: String,
    pub label: String,
    /// Hosts it may be filled on: the host itself and its subdomains.
    pub sites: Vec<String>,
    pub sealed: Sealed,
}

/// One use, kept until FeedHQ has it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Use {
    #[serde(rename = "loginId", skip_serializing_if = "Option::is_none")]
    pub login_id: Option<String>,
    /// The front tab's host when it was asked.
    pub site: String,
    /// "username", "password" or "both".
    pub field: String,
    /// "filled", "refused" or "seen".
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The chat's title.
    pub chat: String,
    pub at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct VaultFile {
    #[serde(default)]
    v: u32,
    #[serde(default, rename = "publicKey")]
    public_key: Option<String>,
    /// The Mac's P-256 private key, under the at-rest key.
    #[serde(default)]
    secret: Option<Boxed>,
    #[serde(default)]
    logins: Vec<Login>,
    #[serde(default)]
    uses: Vec<Use>,
}

fn rest_cipher(local: &[u8], server: &[u8]) -> Result<Aes256Gcm, String> {
    let ikm = Zeroizing::new([local, server].concat());
    let mut okm = Zeroizing::new([0u8; 32]);
    Hkdf::<Sha256>::new(None, &ikm).expand(REST_INFO, okm.as_mut()).map_err(|_| "Couldn't make the key.".to_string())?;
    Aes256Gcm::new_from_slice(okm.as_ref()).map_err(|_| "Couldn't make the key.".to_string())
}

fn box_secret(cipher: &Aes256Gcm, secret: &SecretKey) -> Result<Boxed, String> {
    let iv = random::<12>()?;
    let bytes = Zeroizing::new(secret.to_bytes().to_vec());
    let ct = cipher.encrypt(Nonce::from_slice(&iv), Payload { msg: &bytes, aad: SECRET_AAD }).map_err(|_| "Couldn't lock the key.".to_string())?;
    Ok(Boxed { iv: b64(&iv), ct: b64(&ct) })
}

fn unbox_secret(cipher: &Aes256Gcm, boxed: &Boxed) -> Result<SecretKey, String> {
    let iv = unb64(&boxed.iv)?;
    if iv.len() != 12 {
        return Err("The vault's key is broken.".into());
    }
    let ct = unb64(&boxed.ct)?;
    let bytes = Zeroizing::new(cipher.decrypt(Nonce::from_slice(&iv), Payload { msg: &ct, aad: SECRET_AAD }).map_err(|_| "The vault's key doesn't open.".to_string())?);
    SecretKey::from_slice(&bytes).map_err(|_| "The vault's key is broken.".to_string())
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

// ---------- Sites ----------

/// "https://www.Corsair.com/support?x" or "corsair.com" → "corsair.com".
pub fn normalize_site(s: &str) -> Option<String> {
    let s = s.trim().to_lowercase();
    let rest = s.split_once("://").map(|(_, r)| r).unwrap_or(&s);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = host.split(':').next().unwrap_or("").trim_end_matches('.');
    let host = host.strip_prefix("www.").unwrap_or(host);
    let ok = host.contains('.') && host.len() <= 253 && host.split('.').all(|p| !p.is_empty() && p.len() <= 63 && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    ok.then(|| host.to_string())
}

/// Whether a tab's host is one of a login's sites (or under one).
pub fn site_matches(host: &str, sites: &[String]) -> bool {
    let Some(host) = normalize_site(host) else { return false };
    sites.iter().filter_map(|s| normalize_site(s)).any(|s| host == s || host.ends_with(&format!(".{s}")))
}

/// The front tab's URL, checked: https only. Gives back the host.
pub fn tab_host(url: &str) -> Result<String, String> {
    let u = url.trim();
    if !u.to_lowercase().starts_with("https://") {
        return Err("The sign-in page isn't on https, so Billable won't fill it.".into());
    }
    normalize_site(u).ok_or_else(|| "Couldn't read the front tab's address.".to_string())
}

/// What the focused box is, from macOS accessibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Focus {
    Password,
    Text,
    Other(String),
}

pub fn focus_of(role: &str, subrole: &str) -> Focus {
    if subrole == "AXSecureTextField" || role == "AXSecureTextField" {
        Focus::Password
    } else if matches!(role, "AXTextField" | "AXComboBox" | "AXTextArea" | "AXSearchField") {
        Focus::Text
    } else {
        Focus::Other(role.to_string())
    }
}

// ---------- The vault ----------

/// A filled value, when, and its login.
type Watched = (Instant, Zeroizing<String>, Option<String>);

struct Inner {
    file: VaultFile,
    /// FeedHQ's half of the at-rest key, in memory only.
    server: Option<Zeroizing<[u8; 32]>>,
    /// Values filled per chat, watched for in what the chat says.
    watched: HashMap<String, Vec<Watched>>,
}

pub struct Vault {
    path: PathBuf,
    secrets: Arc<dyn SecretStore>,
    account: String,
    inner: Mutex<Inner>,
    poke: AtomicBool,
}

fn local_account(origin: &str) -> String {
    format!("vault {}", origin.trim_end_matches('/'))
}

impl Vault {
    pub fn new(path: PathBuf, secrets: Arc<dyn SecretStore>, origin: &str) -> Vault {
        let file = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<VaultFile>(&b).ok()).unwrap_or_default();
        Vault { path, secrets, account: local_account(origin), inner: Mutex::new(Inner { file, server: None, watched: HashMap::new() }), poke: AtomicBool::new(false) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn save(&self, file: &VaultFile) {
        match serde_json::to_vec_pretty(file) {
            Ok(b) => {
                if let Err(e) = write_private(&self.path, &b) {
                    eprintln!("[vault] saving: {e}");
                }
            }
            Err(e) => eprintln!("[vault] saving: {e}"),
        }
    }

    fn local_half(&self, make: bool) -> Result<Zeroizing<Vec<u8>>, String> {
        if let Some(v) = self.secrets.get(&self.account).and_then(|s| unb64(&s).ok()).filter(|v| v.len() == 32) {
            return Ok(Zeroizing::new(v));
        }
        if !make {
            return Err("This Mac's half of the vault key is missing.".into());
        }
        let fresh = random::<32>()?;
        self.secrets.set(&self.account, &b64(&fresh)).map_err(|e| format!("Couldn't keep the vault key: {e}"))?;
        Ok(Zeroizing::new(fresh.to_vec()))
    }

    /// The Mac's private key, opened for one use.
    fn secret(&self, inner: &Inner) -> Result<SecretKey, String> {
        let server = inner.server.as_ref().ok_or("The vault is locked until Billable reaches FeedHQ. Try again in a minute.")?;
        let boxed = inner.file.secret.as_ref().ok_or("The vault isn't set up yet.")?;
        let local = self.local_half(false)?;
        unbox_secret(&rest_cipher(&local, server.as_ref())?, boxed)
    }

    /// This Mac's public key (made on first use, once FeedHQ's half is known).
    pub fn public_key(&self) -> Option<String> {
        self.lock().file.public_key.clone()
    }

    /// FeedHQ's half arrived: open the key, or make a new one if there's none
    /// or it no longer opens (then the old logins are unreadable and dropped,
    /// and FeedHQ asks for them again).
    pub fn unlock(&self, server: &[u8]) -> Result<bool, String> {
        if server.len() != 32 {
            return Err("FeedHQ's vault key is the wrong size.".into());
        }
        let mut inner = self.lock();
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(server);
        inner.server = Some(key);
        if inner.file.secret.is_some() && inner.file.public_key.is_some() && self.secret(&inner).is_ok() {
            return Ok(false);
        }
        let local = self.local_half(true)?;
        let secret = new_secret()?;
        let boxed = box_secret(&rest_cipher(&local, server)?, &secret)?;
        let had = !inner.file.logins.is_empty();
        inner.file = VaultFile { v: 1, public_key: Some(public_key_b64(&secret)), secret: Some(boxed), logins: Vec::new(), uses: std::mem::take(&mut inner.file.uses) };
        let file = inner.file.clone();
        drop(inner);
        self.save(&file);
        if had {
            eprintln!("[vault] the old key no longer opens; made a new one");
        }
        Ok(true)
    }

    /// The logins kept here (ids, labels, sites; never values).
    pub fn logins(&self) -> Vec<(String, String, Vec<String>)> {
        self.lock().file.logins.iter().map(|l| (l.id.clone(), l.label.clone(), l.sites.clone())).collect()
    }

    /// New logins from FeedHQ, and the ids it still has. Gives back the ids
    /// that didn't open (sealed for another key, or broken).
    pub fn apply(&self, add: Vec<Login>, keep: &[String]) -> Vec<String> {
        let mut inner = self.lock();
        let secret = self.secret(&inner).ok();
        let mut bad = Vec::new();
        let mut changed = false;
        for login in add {
            let opens = secret.as_ref().is_some_and(|s| open(s, &login.id, &login.sealed).is_ok());
            if !opens {
                bad.push(login.id);
                continue;
            }
            let sites: Vec<String> = login.sites.iter().filter_map(|s| normalize_site(s)).collect();
            if sites.is_empty() {
                bad.push(login.id);
                continue;
            }
            inner.file.logins.retain(|l| l.id != login.id);
            inner.file.logins.push(Login { sites, ..login });
            changed = true;
        }
        let before = inner.file.logins.len();
        inner.file.logins.retain(|l| keep.contains(&l.id));
        changed |= inner.file.logins.len() != before;
        if changed {
            let file = inner.file.clone();
            drop(inner);
            self.save(&file);
        }
        bad
    }

    fn log(&self, u: Use) {
        let mut inner = self.lock();
        inner.file.uses.push(u);
        let n = inner.file.uses.len();
        if n > MAX_USES_KEPT {
            inner.file.uses.drain(..n - MAX_USES_KEPT);
        }
        let file = inner.file.clone();
        drop(inner);
        self.save(&file);
        self.poke.store(true, Ordering::SeqCst);
    }

    fn pending_uses(&self) -> Vec<Use> {
        self.lock().file.uses.clone()
    }

    fn uses_sent(&self, n: usize) {
        let mut inner = self.lock();
        let n = n.min(inner.file.uses.len());
        inner.file.uses.drain(..n);
        let file = inner.file.clone();
        drop(inner);
        self.save(&file);
    }

    /// Which login fits the front tab (and the one asked for, if two do).
    fn pick(&self, host: &str, asked: Option<&str>) -> Result<Login, String> {
        let inner = self.lock();
        let fits: Vec<&Login> = inner.file.logins.iter().filter(|l| site_matches(host, &l.sites)).collect();
        let asked = asked.map(|a| a.trim().to_lowercase()).filter(|a| !a.is_empty());
        let chosen: Vec<&Login> = match &asked {
            Some(a) if fits.len() > 1 => fits.iter().copied().filter(|l| l.label.to_lowercase().contains(a.as_str()) || l.id == *a).collect(),
            _ => fits.clone(),
        };
        match chosen.as_slice() {
            [one] => Ok((*one).clone()),
            [] if fits.is_empty() => Err(format!("There's no saved login for {host}. Don't type or ask for a password: report that you need a login for {host}, and stop.")),
            [] => Err(format!("No saved login for {host} is called that. The ones here: {}.", fits.iter().map(|l| format!("\"{}\"", l.label)).collect::<Vec<_>>().join(", "))),
            many => Err(format!("More than one login is saved for {host}: {}. Say which in `login`.", many.iter().map(|l| format!("\"{}\"", l.label)).collect::<Vec<_>>().join(", "))),
        }
    }

    /// Open a login for a fill. The caller types and drops it.
    fn reveal(&self, login: &Login) -> Result<Plain, String> {
        let inner = self.lock();
        let secret = self.secret(&inner)?;
        open(&secret, &login.id, &login.sealed)
    }

    fn watch(&self, thread: &str, value: &str, login: &str) {
        if value.chars().count() < MIN_WATCH_LEN {
            return;
        }
        let mut inner = self.lock();
        let list = inner.watched.entry(thread.to_string()).or_default();
        list.retain(|(at, v, _)| at.elapsed() < WATCH_FOR && v.as_str() != value);
        list.push((Instant::now(), Zeroizing::new(value.to_string()), Some(login.to_string())));
    }

    fn holds_filled(&self, text: &str) -> bool {
        self.lock().watched.values().flatten().any(|(at, v, _)| at.elapsed() < WATCH_FOR && text.contains(v.as_str()))
    }

    /// Replace any value this chat filled. Gives back whether anything was.
    pub fn scrub(&self, thread: &str, text: &mut String) -> bool {
        let hits: Vec<Option<String>> = {
            let mut inner = self.lock();
            let Some(list) = inner.watched.get_mut(thread) else { return false };
            list.retain(|(at, _, _)| at.elapsed() < WATCH_FOR);
            let mut hits = Vec::new();
            for (_, v, login) in list.iter() {
                if text.contains(v.as_str()) {
                    *text = text.replace(v.as_str(), REDACTED);
                    hits.push(login.clone());
                }
            }
            hits
        };
        for login in &hits {
            self.log(Use { login_id: login.clone(), site: String::new(), field: "password".into(), outcome: "seen".into(), reason: Some("A saved value showed up in the chat and was removed.".into()), chat: String::new(), at: crate::util::now_iso() });
        }
        !hits.is_empty()
    }
}

// ---------- The one vault, for the engine ----------

fn slot() -> &'static Mutex<Option<Arc<Vault>>> {
    static SLOT: OnceLock<Mutex<Option<Arc<Vault>>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// The app sets this once it knows the data folder.
pub fn install(v: Option<Arc<Vault>>) {
    *slot().lock().unwrap_or_else(|p| p.into_inner()) = v;
}

pub fn current() -> Option<Arc<Vault>> {
    slot().lock().ok()?.clone()
}

/// Replace a filled value in a chat's text (no vault: nothing to do).
pub fn scrub(thread: &str, text: &mut String) -> bool {
    current().is_some_and(|v| v.scrub(thread, text))
}

/// Whether text holds anything Billable filled lately, in any chat.
pub(crate) fn holds_filled(text: &str) -> bool {
    current().is_some_and(|v| v.holds_filled(text))
}

/// The tool, for `tools/list` (only for chats with Chrome on).
pub fn tools() -> Vec<Value> {
    let Some(v) = current() else { return Vec::new() };
    let logins = v.logins();
    let saved = if logins.is_empty() {
        "No logins are saved on this Mac yet.".to_string()
    } else {
        format!("Saved on this Mac: {}.", logins.iter().map(|(_, label, sites)| format!("{label} ({})", sites.join(", "))).collect::<Vec<_>>().join("; "))
    };
    vec![json!({
        "name": TOOL,
        "description": format!("Sign in with a login the person saved in FeedHQ, without seeing it. Click into the email/username box (field \"username\" or \"both\") or the password box (field \"password\") in Chrome first, then call this: Billable checks the front tab's site and the focused box and types the value itself. You never get the value: never type, read back, reveal or ask for a password, and never read a password box's contents. Press the page's own sign-in button afterwards. If a verification code or CAPTCHA comes next, hand the browser to the person. {saved}"),
        "inputSchema": {"type": "object", "properties": {
            "field": {"type": "string", "enum": ["username", "password", "both"], "description": "\"both\": types the username, Tab, then the password (when both boxes are on one page)."},
            "login": {"type": "string", "description": "Which saved login, by its name, only when more than one is saved for this site."}
        }, "required": ["field"]}
    })]
}

// ---------- Filling ----------

/// What the Mac does to fill (the real one types in Chrome; tests fake it).
pub trait Filler {
    /// Bring Chrome forward and read its front tab's URL and the focused box.
    fn front(&self) -> Result<(String, Focus), String>;
    fn type_text(&self, text: &str) -> Result<(), String>;
    fn tab(&self) -> Result<(), String>;
}

/// `vault_sign_in`, start to end. The answer never holds the value.
pub fn sign_in(vault: &Vault, filler: &dyn Filler, thread: &str, chat: &str, args: &Value) -> Result<String, String> {
    let field = args.get("field").and_then(Value::as_str).unwrap_or("").to_string();
    if !matches!(field.as_str(), "username" | "password" | "both") {
        return Err("Say field: \"username\", \"password\" or \"both\".".into());
    }
    let asked = args.get("login").and_then(Value::as_str);
    let refuse = |site: &str, login: Option<&str>, why: String| {
        vault.log(Use { login_id: login.map(str::to_string), site: site.to_string(), field: field.clone(), outcome: "refused".into(), reason: Some(crate::util::cut(&why, 200)), chat: chat.to_string(), at: crate::util::now_iso() });
        Err(why)
    };
    let (url, focus) = match filler.front() {
        Ok(f) => f,
        Err(e) => return refuse("", None, e),
    };
    let host = match tab_host(&url) {
        Ok(h) => h,
        Err(e) => return refuse(&normalize_site(&url).unwrap_or_default(), None, e),
    };
    let login = match vault.pick(&host, asked) {
        Ok(l) => l,
        Err(e) => return refuse(&host, None, e),
    };
    let want = if field == "password" { Focus::Password } else { Focus::Text };
    let fits = |f: &Focus| match want {
        Focus::Password => *f == Focus::Password,
        _ => matches!(f, Focus::Text),
    };
    if !fits(&focus) {
        let why = match want {
            Focus::Password => format!("The focused box on {host} isn't a password box, so Billable didn't type. Click the password box and call this again with field \"password\"."),
            _ => format!("The focused box on {host} isn't a text box, so Billable didn't type. Click the email or username box and try again."),
        };
        return refuse(&host, Some(&login.id), why);
    }
    let plain = match vault.reveal(&login) {
        Ok(p) => p,
        Err(e) => return refuse(&host, Some(&login.id), e),
    };
    let missing = match field.as_str() {
        "username" => plain.u.is_empty(),
        "password" => plain.p.is_empty(),
        _ => plain.u.is_empty() || plain.p.is_empty(),
    };
    if missing {
        return refuse(&host, Some(&login.id), format!("The saved login \"{}\" has no {field}. Report that it needs one.", login.label));
    }
    let typed = (|| -> Result<(), String> {
        if field != "password" {
            filler.type_text(&plain.u)?;
        }
        if field == "both" {
            filler.tab()?;
            // The password goes only into a password box, checked again.
            let (url2, focus2) = filler.front()?;
            if tab_host(&url2).ok().as_deref() != Some(host.as_str()) || focus2 != Focus::Password {
                return Err(format!("Typed the username, but Tab didn't land on a password box on {host}. Click the password box and call this again with field \"password\"."));
            }
        }
        if field != "username" {
            filler.type_text(&plain.p)?;
        }
        Ok(())
    })();
    if field != "password" {
        vault.watch(thread, &plain.u, &login.id);
    }
    if field != "username" {
        vault.watch(thread, &plain.p, &login.id);
    }
    drop(plain);
    if let Err(e) = typed {
        return refuse(&host, Some(&login.id), e);
    }
    vault.log(Use { login_id: Some(login.id.clone()), site: host.clone(), field: field.clone(), outcome: "filled".into(), reason: None, chat: chat.to_string(), at: crate::util::now_iso() });
    let what = match field.as_str() {
        "username" => "the username",
        "password" => "the password",
        _ => "the username and password",
    };
    Ok(format!("Filled {what} for \"{}\" on {host}. You don't get the value. Now press the page's sign-in button.", login.label))
}

/// The real filler: Chrome through AppleScript and macOS accessibility, the
/// keyboard through Billable's computer tools.
pub struct ChromeFiller;

impl Filler for ChromeFiller {
    fn front(&self) -> Result<(String, Focus), String> {
        mac::front()
    }
    fn type_text(&self, text: &str) -> Result<(), String> {
        crate::computer::perform("computer_type", &json!({ "text": text })).map(|_| ())
    }
    fn tab(&self) -> Result<(), String> {
        crate::computer::perform("computer_key", &json!({ "keys": "tab" })).map(|_| ())?;
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::{
        ffi::{c_void, CStr},
        process::Command,
        time::Duration,
    };

    use super::{focus_of, Focus};
    use crate::process::run_with_timeout;

    type Ref = *const c_void;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> Ref;
        fn AXUIElementCopyAttributeValue(element: Ref, attribute: Ref, value: *mut Ref) -> i32;
        fn AXUIElementSetAttributeValue(element: Ref, attribute: Ref, value: Ref) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: Ref;
        fn CFRelease(r: Ref);
        fn CFStringCreateWithCString(alloc: Ref, s: *const i8, encoding: u32) -> Ref;
        fn CFStringGetCString(s: Ref, buf: *mut i8, size: isize, encoding: u32) -> u8;
        fn CFGetTypeID(r: Ref) -> usize;
        fn CFStringGetTypeID() -> usize;
    }
    const UTF8: u32 = 0x0800_0100;

    struct Cf(Ref);
    impl Drop for Cf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) }
            }
        }
    }

    fn cfstr(s: &str) -> Cf {
        let c = std::ffi::CString::new(s).unwrap_or_default();
        Cf(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), UTF8) })
    }

    fn attr(el: Ref, name: &str) -> Option<Cf> {
        let key = cfstr(name);
        let mut out: Ref = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(el, key.0, &mut out) };
        (err == 0 && !out.is_null()).then_some(Cf(out))
    }

    fn string(v: &Cf) -> String {
        unsafe {
            if CFGetTypeID(v.0) != CFStringGetTypeID() {
                return String::new();
            }
            let mut buf = [0i8; 256];
            if CFStringGetCString(v.0, buf.as_mut_ptr(), buf.len() as isize, UTF8) == 0 {
                return String::new();
            }
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    }

    fn osascript(script: &str) -> Result<String, String> {
        let out = run_with_timeout(Command::new("/usr/bin/osascript").args(["-e", script]), Duration::from_secs(10)).ok_or("Chrome didn't answer.")?;
        if out.status != Some(0) {
            let e = out.stderr;
            if e.contains("-1743") || e.to_lowercase().contains("not authorized") {
                let _ = Command::new("/usr/bin/open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Automation").spawn();
                return Err("Billable isn't allowed to read Chrome's address. The person allows it in System Settings → Privacy & Security → Automation (Billable → Google Chrome). Report that, then stop.".into());
            }
            return Err("Chrome isn't open with a window. Open the sign-in page in Chrome first.".into());
        }
        Ok(out.stdout.trim().to_string())
    }

    fn chrome_pid() -> Option<i32> {
        let out = run_with_timeout(Command::new("/usr/bin/pgrep").args(["-x", "Google Chrome"]), Duration::from_secs(3))?;
        out.stdout.lines().next()?.trim().parse().ok()
    }

    /// The focused element's role and subrole in Chrome (accessibility on).
    fn focused(pid: i32) -> (String, String) {
        unsafe {
            let app = Cf(AXUIElementCreateApplication(pid));
            if app.0.is_null() {
                return (String::new(), String::new());
            }
            // Chrome builds its web accessibility tree only when asked to.
            let manual = cfstr("AXManualAccessibility");
            AXUIElementSetAttributeValue(app.0, manual.0, kCFBooleanTrue);
            let enhanced = cfstr("AXEnhancedUserInterface");
            AXUIElementSetAttributeValue(app.0, enhanced.0, kCFBooleanTrue);
            let Some(el) = attr(app.0, "AXFocusedUIElement") else { return (String::new(), String::new()) };
            let role = attr(el.0, "AXRole").map(|v| string(&v)).unwrap_or_default();
            let sub = attr(el.0, "AXSubrole").map(|v| string(&v)).unwrap_or_default();
            (role, sub)
        }
    }

    pub fn front() -> Result<(String, Focus), String> {
        if unsafe { AXIsProcessTrusted() } == 0 {
            return Err("Billable needs Accessibility to type. The person can turn it on in Agents → Tools. Report that, then stop.".into());
        }
        let url = osascript("tell application \"Google Chrome\"\nactivate\nreturn URL of active tab of front window\nend tell")?;
        std::thread::sleep(Duration::from_millis(250));
        let pid = chrome_pid().ok_or("Chrome isn't running.")?;
        let (mut role, mut sub) = focused(pid);
        // The first ask can come before Chrome has built its tree.
        for _ in 0..3 {
            if !role.is_empty() && role != "AXWebArea" && role != "AXWindow" {
                break;
            }
            std::thread::sleep(Duration::from_millis(400));
            (role, sub) = focused(pid);
        }
        Ok((url, focus_of(&role, &sub)))
    }
}

#[cfg(not(target_os = "macos"))]
mod mac {
    use super::Focus;
    pub fn front() -> Result<(String, Focus), String> {
        Err("Saved logins need a Mac.".into())
    }
}

// ---------- Checking in with FeedHQ ----------

/// What FeedHQ answers a check-in with.
#[derive(Deserialize, Default)]
struct SyncReply {
    #[serde(default, rename = "serverKey")]
    server_key: Option<String>,
    #[serde(default)]
    add: Vec<Login>,
    #[serde(default)]
    keep: Vec<String>,
}

/// One check-in's body (pure, for tests).
fn sync_body(vault: &Vault, device: Option<&str>, bad: &[String]) -> (Value, usize) {
    let uses = vault.pending_uses();
    let n = uses.len();
    let body = json!({
        "device": device,
        "publicKey": vault.public_key(),
        "have": vault.logins().into_iter().map(|(id, _, _)| id).collect::<Vec<_>>(),
        "bad": bad,
        "uses": uses,
    });
    (body, n)
}

/// Apply FeedHQ's answer. Gives back ids that didn't open, and whether to
/// check in again at once (a new key to tell FeedHQ about).
fn sync_apply(vault: &Vault, reply: SyncReply) -> Result<(Vec<String>, bool), String> {
    let server = Zeroizing::new(unb64(reply.server_key.as_deref().ok_or("FeedHQ sent no vault key.")?)?);
    let fresh = vault.unlock(&server)?;
    if fresh {
        return Ok((Vec::new(), true));
    }
    Ok((vault.apply(reply.add, &reply.keep), false))
}

pub struct VaultLink {
    stop: Arc<AtomicBool>,
}

impl VaultLink {
    pub fn start(vault: Arc<Vault>, origin: &str, token: &str, device: Option<String>) -> VaultLink {
        let stop = Arc::new(AtomicBool::new(false));
        let (origin, token, flag) = (origin.trim_end_matches('/').to_string(), token.to_string(), stop.clone());
        std::thread::Builder::new()
            .name("billable-vault".into())
            .spawn(move || {
                let http: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).http_status_as_error(false).user_agent(format!("Billable/{}", env!("CARGO_PKG_VERSION"))).build().into();
                let mut bad: Vec<String> = Vec::new();
                let mut failures = 0u32;
                while !flag.load(Ordering::SeqCst) {
                    let (body, n) = sync_body(&vault, device.as_deref(), &bad);
                    let res = http
                        .post(format!("{origin}/api/vault/mac"))
                        .header("Authorization", format!("Bearer {token}"))
                        .header("X-Billable-App-Version", env!("CARGO_PKG_VERSION"))
                        .header("Content-Type", "application/json")
                        .send(body.to_string().as_bytes())
                        .map_err(|e| e.to_string())
                        .map(|mut r| (r.status().as_u16(), r.body_mut().read_to_string().unwrap_or_default()));
                    let mut again = false;
                    match res {
                        Ok((200, text)) => {
                            failures = 0;
                            vault.uses_sent(n);
                            match serde_json::from_str::<SyncReply>(&text).map_err(|e| e.to_string()).and_then(|r| sync_apply(&vault, r)) {
                                Ok((b, a)) => {
                                    bad = b;
                                    again = a || !bad.is_empty();
                                }
                                Err(e) => eprintln!("[vault] {e}"),
                            }
                        }
                        // A connection FeedHQ refused, or a FeedHQ without the vault yet.
                        Ok((401 | 404, _)) => failures = failures.saturating_add(6),
                        Ok((status, _)) => {
                            failures += 1;
                            eprintln!("[vault] FeedHQ answered {status}");
                        }
                        Err(e) => {
                            failures += 1;
                            eprintln!("[vault] couldn't reach FeedHQ: {}", crate::util::cut(&e, 200));
                        }
                    }
                    let wait = if again { Duration::from_secs(1) } else if failures == 0 { SYNC_EVERY } else { Duration::from_secs((30 * 2u64.pow(failures.min(5))).min(1800)) };
                    let until = Instant::now() + wait;
                    while Instant::now() < until && !flag.load(Ordering::SeqCst) {
                        if vault.poke.swap(false, Ordering::SeqCst) && failures == 0 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
            })
            .ok();
        VaultLink { stop }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::MemorySecrets;

    fn vault(dir: &Path) -> (Arc<Vault>, Arc<MemorySecrets>) {
        let secrets = Arc::new(MemorySecrets::default());
        (Arc::new(Vault::new(dir.join("vault.json"), secrets.clone(), "https://feedhq.app")), secrets)
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("billable-vault-{name}-{}", crate::util::uuid()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ready(v: &Vault, server: &[u8; 32]) -> Vec<u8> {
        assert!(v.unlock(server).unwrap());
        unb64(&v.public_key().unwrap()).unwrap()
    }

    fn login(pubkey: &[u8], id: &str, sites: &[&str], u: &str, p: &str) -> Login {
        Login { id: id.into(), label: "Corsair".into(), sites: sites.iter().map(|s| s.to_string()).collect(), sealed: seal(pubkey, id, &Plain { u: u.into(), p: p.into() }).unwrap() }
    }

    struct Fake {
        url: String,
        focus: Mutex<Vec<Focus>>,
        typed: Mutex<Vec<String>>,
    }
    impl Filler for Fake {
        fn front(&self) -> Result<(String, Focus), String> {
            let mut f = self.focus.lock().unwrap();
            Ok((self.url.clone(), if f.len() > 1 { f.remove(0) } else { f[0].clone() }))
        }
        fn type_text(&self, t: &str) -> Result<(), String> {
            self.typed.lock().unwrap().push(t.to_string());
            Ok(())
        }
        fn tab(&self) -> Result<(), String> {
            self.typed.lock().unwrap().push("<tab>".into());
            Ok(())
        }
    }
    fn fake(url: &str, focus: Vec<Focus>) -> Fake {
        Fake { url: url.into(), focus: Mutex::new(focus), typed: Mutex::default() }
    }

    #[test]
    fn seal_and_open_round_trip_bound_to_the_id() {
        let k = new_secret().unwrap();
        let pk = k.public_key().to_encoded_point(false).as_bytes().to_vec();
        let s = seal(&pk, "l1", &Plain { u: "todd@example.com".into(), p: "hunter2!".into() }).unwrap();
        let p = open(&k, "l1", &s).unwrap();
        assert_eq!((p.u.as_str(), p.p.as_str()), ("todd@example.com", "hunter2!"));
        // Moved onto another login, or opened with another key: no.
        assert!(open(&k, "l2", &s).is_err());
        assert!(open(&new_secret().unwrap(), "l1", &s).is_err());
    }

    #[test]
    fn sites_match_the_host_and_its_subdomains_only() {
        let sites = vec!["corsair.com".to_string()];
        assert!(site_matches("www.corsair.com", &sites));
        assert!(site_matches("help.corsair.com", &sites));
        assert!(!site_matches("corsair.com.evil.io", &sites));
        assert!(!site_matches("notcorsair.com", &sites));
        assert_eq!(normalize_site("https://user@WWW.Corsair.com:443/x?y"), Some("corsair.com".into()));
        assert_eq!(normalize_site("localhost"), None);
        assert!(tab_host("http://corsair.com/login").is_err());
        assert_eq!(tab_host("https://help.corsair.com/login").unwrap(), "help.corsair.com");
    }

    #[test]
    fn the_key_at_rest_needs_both_halves() {
        let dir = tmp("rest");
        let (v, secrets) = vault(&dir);
        let pk = ready(&v, &[7; 32]);
        let raw = std::fs::read_to_string(dir.join("vault.json")).unwrap();
        assert!(!raw.contains("hunter"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join("vault.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(v.apply(vec![login(&pk, "l1", &["corsair.com"], "u@x.com", "hunter22")], &["l1".into()]).is_empty());
        assert!(!std::fs::read_to_string(dir.join("vault.json")).unwrap().contains("hunter22"));
        // The same file and local half, FeedHQ's half again: opens, same key.
        let again = Arc::new(Vault::new(dir.join("vault.json"), secrets.clone(), "https://feedhq.app"));
        assert!(!again.unlock(&[7; 32]).unwrap());
        assert_eq!(again.logins().len(), 1);
        // Another server half: it can't open, so a fresh key and no logins.
        let other = Arc::new(Vault::new(dir.join("vault.json"), secrets, "https://feedhq.app"));
        assert!(other.unlock(&[8; 32]).unwrap());
        assert!(other.logins().is_empty());
        assert_ne!(other.public_key().unwrap(), b64(&pk));
    }

    #[test]
    fn logins_for_another_key_are_refused_and_removed_ones_go() {
        let dir = tmp("apply");
        let (v, _) = vault(&dir);
        let pk = ready(&v, &[1; 32]);
        let stranger = new_secret().unwrap().public_key().to_encoded_point(false).as_bytes().to_vec();
        let bad = v.apply(vec![login(&pk, "a", &["corsair.com"], "u", "p1234"), login(&stranger, "b", &["x.com"], "u", "p")], &["a".into(), "b".into()]);
        assert_eq!(bad, vec!["b".to_string()]);
        assert_eq!(v.logins().len(), 1);
        v.apply(Vec::new(), &[]);
        assert!(v.logins().is_empty());
    }

    #[test]
    fn fills_only_on_the_right_site_and_the_right_box() {
        let dir = tmp("fill");
        let (v, _) = vault(&dir);
        let pk = ready(&v, &[2; 32]);
        v.apply(vec![login(&pk, "a", &["corsair.com"], "todd@example.com", "s3cret-pass")], &["a".into()]);

        // Another site: refused, nothing typed.
        let f = fake("https://corsair.com.evil.io/login", vec![Focus::Password]);
        let e = sign_in(&v, &f, "t1", "Chair claim", &json!({"field": "password"})).unwrap_err();
        assert!(e.contains("no saved login"), "{e}");
        assert!(f.typed.lock().unwrap().is_empty());

        // The right site but a plain text box for the password: refused.
        let f = fake("https://www.corsair.com/login", vec![Focus::Text]);
        assert!(sign_in(&v, &f, "t1", "Chair claim", &json!({"field": "password"})).is_err());
        assert!(f.typed.lock().unwrap().is_empty());

        // Plain http: refused.
        let f = fake("http://www.corsair.com/login", vec![Focus::Password]);
        assert!(sign_in(&v, &f, "t1", "Chair claim", &json!({"field": "password"})).is_err());

        // Both: username, Tab, a password box again, the password.
        let f = fake("https://www.corsair.com/login", vec![Focus::Text, Focus::Password]);
        let ok = sign_in(&v, &f, "t1", "Chair claim", &json!({"field": "both"})).unwrap();
        assert!(!ok.contains("s3cret") && !ok.contains("todd@"), "{ok}");
        assert_eq!(*f.typed.lock().unwrap(), vec!["todd@example.com", "<tab>", "s3cret-pass"]);

        // Tab that doesn't land on a password box: the password isn't typed.
        let f = fake("https://www.corsair.com/login", vec![Focus::Text, Focus::Text]);
        assert!(sign_in(&v, &f, "t1", "Chair claim", &json!({"field": "both"})).is_err());
        assert_eq!(*f.typed.lock().unwrap(), vec!["todd@example.com", "<tab>"]);

        // Every use is logged, and none of them holds a value.
        let uses = v.pending_uses();
        assert_eq!(uses.iter().filter(|u| u.outcome == "filled").count(), 1);
        assert!(uses.iter().filter(|u| u.outcome == "refused").count() >= 4);
        let logged = serde_json::to_string(&uses).unwrap();
        assert!(!logged.contains("s3cret") && !logged.contains("todd@example"));
        assert!(!std::fs::read_to_string(dir.join("vault.json")).unwrap().contains("s3cret"));
    }

    #[test]
    fn a_filled_value_is_scrubbed_from_that_chat() {
        let dir = tmp("scrub");
        let (v, _) = vault(&dir);
        let pk = ready(&v, &[3; 32]);
        v.apply(vec![login(&pk, "a", &["corsair.com"], "todd@example.com", "s3cret-pass")], &["a".into()]);
        let f = fake("https://corsair.com/", vec![Focus::Password]);
        sign_in(&v, &f, "t1", "c", &json!({"field": "password"})).unwrap();
        let mut said = "The box says s3cret-pass".to_string();
        assert!(v.scrub("t1", &mut said));
        assert_eq!(said, format!("The box says {REDACTED}"));
        let mut other = "s3cret-pass".to_string();
        assert!(!v.scrub("t2", &mut other));
        assert!(v.pending_uses().iter().any(|u| u.outcome == "seen"));
    }

    #[test]
    fn two_logins_for_one_site_need_a_name() {
        let dir = tmp("two");
        let (v, _) = vault(&dir);
        let pk = ready(&v, &[4; 32]);
        let mut b = login(&pk, "b", &["amazon.ca"], "work@x.com", "pw-work");
        b.label = "Amazon work".into();
        let mut a = login(&pk, "a", &["amazon.ca"], "me@x.com", "pw-home");
        a.label = "Amazon home".into();
        v.apply(vec![a, b], &["a".into(), "b".into()]);
        let f = fake("https://www.amazon.ca/ap/signin", vec![Focus::Password]);
        assert!(sign_in(&v, &f, "t", "c", &json!({"field": "password"})).unwrap_err().contains("More than one"));
        sign_in(&v, &f, "t", "c", &json!({"field": "password", "login": "work"})).unwrap();
        assert_eq!(*f.typed.lock().unwrap(), vec!["pw-work"]);
    }

    #[test]
    fn check_in_body_and_answer() {
        let dir = tmp("sync");
        let (v, _) = vault(&dir);
        // First check-in: no key yet, then FeedHQ's half makes one.
        let (body, _) = sync_body(&v, Some("Mac mini"), &[]);
        assert_eq!(body["publicKey"], Value::Null);
        let (_, again) = sync_apply(&v, SyncReply { server_key: Some(b64(&[9; 32])), ..Default::default() }).unwrap();
        assert!(again);
        let pk = unb64(&v.public_key().unwrap()).unwrap();
        let (bad, again) = sync_apply(&v, SyncReply { server_key: Some(b64(&[9; 32])), add: vec![login(&pk, "a", &["corsair.com"], "u", "pppp")], keep: vec!["a".into()] }).unwrap();
        assert!(bad.is_empty() && !again);
        let (body, _) = sync_body(&v, None, &[]);
        assert_eq!(body["have"], json!(["a"]));
        assert!(!body.to_string().contains("pppp"));
    }
    /// A login sealed by FeedHQ's page (src/lib/vault/seal.ts, WebCrypto in
    /// Node) opens here: the two sides agree on the scheme.
    #[test]
    fn opens_what_feedhqs_page_sealed() {
        let k = SecretKey::from_slice(&[0x11; 32]).unwrap();
        assert_eq!(public_key_b64(&k), "BAIX5hfwtkQ5KCePlpmeaaI6TywVK99tbN9m5bgCgtTtGUp968uXcS0t2jyoWqh2Wlb0X8dYWZZS8ol8ZTBuV5Q");
        let sealed = Sealed { v: 1, epk: "BBT4IJAH4Buf4B5FCnt8iULLfwDgf7nfLeQjs-S22AOPLZfUAZ98eipkQKozdmkuFx1sch2I4JQi3kXiM6G_eA0".into(), iv: "0P74Rs-hgcWXK6d1".into(), ct: "Uk6z4OqZ14jWc_SBo9OoZ0vlHbTLf1ki2LnXxxigLtLK5oBjKSj3ppxLSVhXyWn3absqn_lC76FoeA".into() };
        let p = open(&k, "0b7f6a4e-1f7e-4c55-9d1c-7c1d2a3b4c5d", &sealed).unwrap();
        assert_eq!((p.u.as_str(), p.p.as_str()), ("todd@example.com", "p@ss wörd!"));
    }

}
