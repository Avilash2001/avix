//! "A new version is available": once a day the engine asks GitHub for the latest release
//! (one HTTPS request, nothing about the PC is sent) and the tray + dashboard say so.
//!
//! One-click update: when the user asks, the engine downloads that release's `Avix.exe` and
//! `Avix.exe.sha256` from GitHub, checks the file against the checksum, swaps it in for the
//! running exe (which Windows allows renaming) and starts the new one. It never happens on its
//! own, and never in the middle of a boost.

use crate::ipc::{InstallState, UpdateInfo, UpdateStatus};
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const REPO: &str = "Avilash2001/avix";
const EVERY: Duration = Duration::from_secs(24 * 3600);
/// Don't hit the network right at sign-in.
const FIRST_DELAY: Duration = Duration::from_secs(60);

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The version this build reports (debug builds can pretend to be older, for testing).
pub fn current_version() -> String {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("AVIX_FAKE_VERSION") {
        return v;
    }
    crate::VERSION.to_string()
}

/// "v1.2.3" / "1.2" -> (1, 2, 3); anything unparsable -> None.
pub fn parse(v: &str) -> Option<(u32, u32, u32)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let core = v.split(['-', '+']).next()?;
    let mut it = core.split('.').map(|x| x.parse::<u32>());
    let a = it.next()?.ok()?;
    let b = it.next().unwrap_or(Ok(0)).ok()?;
    let c = it.next().unwrap_or(Ok(0)).ok()?;
    Some((a, b, c))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse(latest), parse(current)), (Some(l), Some(c)) if l > c)
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    checked_at: u64,
    latest: Option<UpdateInfo>,
    /// newest version the tray already announced (so it says it once)
    announced: String,
}

fn path() -> std::path::PathBuf {
    crate::sys::data_dir().join("update.json")
}

fn load() -> Saved {
    std::fs::read_to_string(path()).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(s: &Saved) {
    if let Ok(t) = serde_json::to_string_pretty(s) {
        let _ = std::fs::write(path(), t);
    }
}

/// Ask GitHub for the latest (non-pre-release) version.
pub fn fetch_latest() -> Result<UpdateInfo, String> {
    let body = crate::sys::http::get(
        "api.github.com",
        &format!("/repos/{REPO}/releases/latest"),
        "Accept: application/vnd.github+json\r\n",
        512 * 1024,
    )?;
    let v: serde_json::Value = serde_json::from_str(&body).map_err(|e| format!("unexpected reply: {e}"))?;
    let tag = v.get("tag_name").and_then(|x| x.as_str()).ok_or("no version in reply")?;
    let url = v
        .get("html_url")
        .and_then(|x| x.as_str())
        .filter(|u| u.starts_with(&format!("https://github.com/{REPO}/")))
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/latest"));
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    parse(&version).ok_or_else(|| format!("odd version '{tag}'"))?;
    Ok(UpdateInfo { version, url })
}

// ------------------------------------------------------------------ one-click update

/// SHA-256 (FIPS 180-4), so the download can be checked without another dependency.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01,
        0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
        0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147,
        0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08,
        0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
        0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (a, b) in h.iter_mut().zip(v) {
            *a = a.wrapping_add(b);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The checksum in a `.sha256` file: its first 64 hex digits ("<hash>" or "<hash>  Avix.exe").
pub fn parse_checksum(text: &str) -> Option<String> {
    let t = text.trim_start_matches('\u{feff}').trim();
    let h: String = t.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    (h.len() == 64).then(|| h.to_lowercase())
}

/// Is this plausibly a Windows program (and not an error page)?
fn looks_like_exe(bytes: &[u8]) -> bool {
    bytes.len() > 512 * 1024 && bytes.starts_with(b"MZ")
}

/// Download a release's Avix.exe and check it against the release's own checksum file.
pub fn download(version: &str) -> Result<Vec<u8>, String> {
    parse(version).ok_or("odd version")?;
    // Debug builds: take the "download" from a local file, to test the swap and restart
    // without a real release.
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("AVIX_UPDATE_FROM") {
        return std::fs::read(p).map_err(|e| e.to_string());
    }
    let base = format!("/{REPO}/releases/download/v{version}");
    // one retry: a single timeout shouldn't mean clicking Update again
    let get = |file: &str, max: usize| {
        let path = format!("{base}/{file}");
        crate::sys::http::get_bytes("github.com", &path, "", max).or_else(|_| {
            std::thread::sleep(Duration::from_secs(2));
            crate::sys::http::get_bytes("github.com", &path, "", max)
        })
    };
    let sum = get("Avix.exe.sha256", 4096).map_err(|e| format!("couldn't get the checksum: {e}"))?;
    let want = parse_checksum(&String::from_utf8_lossy(&sum)).ok_or("the release's checksum file is unreadable")?;
    let exe = get("Avix.exe", 64 * 1024 * 1024).map_err(|e| format!("couldn't download Avix.exe: {e}"))?;
    if !looks_like_exe(&exe) {
        return Err("the download isn't a program".into());
    }
    if hex(&sha256(&exe)) != want {
        return Err("the download doesn't match the release's checksum (nothing was installed)".into());
    }
    Ok(exe)
}

fn beside_exe(suffix: &str) -> Result<(PathBuf, PathBuf), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut other = exe.clone().into_os_string();
    other.push(suffix);
    Ok((exe, PathBuf::from(other)))
}

/// Write the verified download next to the running exe as `<exe>.new`.
pub fn stage(bytes: &[u8]) -> Result<PathBuf, String> {
    let (_, new) = beside_exe(".new")?;
    crate::sys::write_durable(&new, bytes).map_err(|e| format!("couldn't write {}: {e}", new.display()))?;
    Ok(new)
}

/// Put the staged file in place of the running exe. The running one is renamed to `<exe>.old`
/// (Windows allows that while it runs) and deleted by the next start. On any failure the
/// original is put back.
pub fn swap_in(new: &Path) -> Result<PathBuf, String> {
    let (exe, old) = beside_exe(".old")?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| format!("couldn't move the current Avix.exe aside: {e}"))?;
    if let Err(e) = std::fs::rename(new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("couldn't put the new Avix.exe in place: {e}"));
    }
    Ok(exe)
}

/// Remove what an update left behind (the previous exe, or a download that was never installed).
pub fn cleanup() {
    for suffix in [".old", ".new"] {
        if let Ok((_, p)) = beside_exe(suffix) {
            let _ = std::fs::remove_file(p);
        }
    }
}

type Slot<T> = Arc<Mutex<Option<T>>>;

/// Lives in the engine: schedules checks on a background thread and remembers the answer.
pub struct Checker {
    saved: Saved,
    started: std::time::Instant,
    running: Option<Slot<Result<UpdateInfo, String>>>,
    error: Option<String>,
    install: InstallState,
    installing: Option<Slot<Result<PathBuf, String>>>,
    staged: Option<PathBuf>,
}

impl Checker {
    pub fn new() -> Self {
        Self {
            saved: load(),
            started: std::time::Instant::now(),
            running: None,
            error: None,
            install: InstallState::Idle,
            installing: None,
            staged: None,
        }
    }

    /// Start downloading the available version (the user clicked Update).
    pub fn start_install(&mut self) {
        let Some(info) = self.available() else { return };
        if self.installing.is_some() || self.install == InstallState::Ready {
            return;
        }
        let slot: Slot<Result<PathBuf, String>> = Arc::new(Mutex::new(None));
        let s2 = slot.clone();
        let spawned = std::thread::Builder::new().name("avix-download".into()).stack_size(512 * 1024).spawn(move || {
            let r = download(&info.version).and_then(|bytes| stage(&bytes));
            if let Ok(mut g) = s2.lock() {
                *g = Some(r);
            }
        });
        if spawned.is_ok() {
            self.installing = Some(slot);
            self.install = InstallState::Downloading;
        }
    }

    /// The verified download waiting to be swapped in, once (the engine installs it when no
    /// boost is running).
    pub fn take_staged(&mut self) -> Option<PathBuf> {
        self.staged.take()
    }

    pub fn has_staged(&self) -> bool {
        self.staged.is_some()
    }

    pub fn install_failed(&mut self, why: String) {
        self.install = InstallState::Failed(why);
    }

    /// Call every tick. Returns a newly found version that hasn't been announced yet.
    pub fn tick(&mut self, enabled: bool, force: bool) -> Option<UpdateInfo> {
        if let Some(slot) = &self.installing {
            if let Some(r) = slot.lock().ok().and_then(|mut g| g.take()) {
                self.installing = None;
                match r {
                    Ok(path) => {
                        self.staged = Some(path);
                        self.install = InstallState::Ready;
                    }
                    Err(e) => {
                        crate::logging::log(&format!("Update failed: {e}"));
                        self.install = InstallState::Failed(e);
                    }
                }
            }
        }
        if let Some(slot) = &self.running {
            let done = slot.lock().ok().and_then(|mut g| g.take());
            if let Some(r) = done {
                self.running = None;
                self.saved.checked_at = now();
                match r {
                    Ok(info) => {
                        self.error = None;
                        self.saved.latest = Some(info);
                    }
                    Err(e) => self.error = Some(e),
                }
                save(&self.saved);
            }
        } else if force
            || (enabled
                && self.started.elapsed() >= FIRST_DELAY
                && now().saturating_sub(self.saved.checked_at) >= EVERY.as_secs())
        {
            let slot = Arc::new(Mutex::new(None));
            let s2 = slot.clone();
            let spawned = std::thread::Builder::new().name("avix-update".into()).stack_size(256 * 1024).spawn(move || {
                let r = fetch_latest();
                if let Ok(mut g) = s2.lock() {
                    *g = Some(r);
                }
            });
            if spawned.is_ok() {
                self.running = Some(slot);
            }
        }
        let avail = self.available()?;
        if self.saved.announced != avail.version {
            self.saved.announced = avail.version.clone();
            save(&self.saved);
            return Some(avail);
        }
        None
    }

    /// A newer version than this one, if the last check found it.
    pub fn available(&self) -> Option<UpdateInfo> {
        self.saved.latest.clone().filter(|l| is_newer(&l.version, &current_version()))
    }

    pub fn status(&self) -> UpdateStatus {
        UpdateStatus {
            current: current_version(),
            available: self.available(),
            checked_secs_ago: (self.saved.checked_at > 0).then(|| now().saturating_sub(self.saved.checked_at)),
            checking: self.running.is_some(),
            error: self.error.clone(),
            install: self.install.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse("v0.1.3"), Some((0, 1, 3)));
        assert_eq!(parse("1.2"), Some((1, 2, 0)));
        assert_eq!(parse("v2.0.0-beta.1"), Some((2, 0, 0)));
        assert_eq!(parse("latest"), None);
        assert!(is_newer("0.1.3", "0.1.2"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.1", "0.1.2"));
        assert!(!is_newer("junk", "0.1.2"));
    }

    #[test]
    fn sha256_matches_the_standard_test_vectors() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // a million 'a's: many blocks, and a length that needs the padding to spill over
        assert_eq!(hex(&sha256(&vec![b'a'; 1_000_000])), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn checksum_files() {
        let h = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(parse_checksum(h).as_deref(), Some(h));
        assert_eq!(parse_checksum(&format!("{}  Avix.exe\r\n", h.to_uppercase())).as_deref(), Some(h));
        assert_eq!(parse_checksum(&format!("\u{feff}{h}\n")).as_deref(), Some(h));
        assert_eq!(parse_checksum("<html>Not Found</html>"), None);
        assert_eq!(parse_checksum(&h[..60]), None);
    }

    /// Needs the network: `cargo test --locked --bin avix -- --ignored downloads`
    #[test]
    #[ignore]
    fn downloads_and_verifies_the_latest_release() {
        let latest = fetch_latest().expect("latest release");
        let exe = download(&latest.version).expect("verified download");
        assert!(looks_like_exe(&exe));
        assert!(download("0.0.1").is_err(), "a release that doesn't exist fails cleanly");
    }

    #[test]
    fn error_pages_are_not_programs() {
        assert!(!looks_like_exe(b"MZ tiny"));
        assert!(!looks_like_exe(&vec![b'<'; 2_000_000]));
        let mut exe = vec![0u8; 2_000_000];
        exe[..2].copy_from_slice(b"MZ");
        assert!(looks_like_exe(&exe));
    }
}
