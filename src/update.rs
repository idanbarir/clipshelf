//! Tells you when a newer ClipShelf is out, and installs it with one click.
//!
//! A few minutes after starting and then twice a day, ClipShelf asks GitHub
//! which release is the latest. Nothing is sent about the user, the computer or
//! the clipboard. When a newer version is there, a notification offers
//! "Update" and the ☰ menu gets an "Update to version …" item.
//!
//! Updating downloads the .deb of that release, checks it against the
//! release's SHA256SUMS file, and installs it through a small helper of
//! the package (`/usr/libexec/clipshelf/install-update`), which the system
//! runs as administrator after asking for the user's password (polkit).
//! Without the package (installed with install.sh, or from source), the button
//! opens the download page instead.

use gtk::gio;
use gtk::prelude::*;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

pub const NOW: &str = env!("CARGO_PKG_VERSION");
const FILES: &str = "https://github.com/idanbarir/clipshelf/releases/download";
pub const PAGE: &str = "https://github.com/idanbarir/clipshelf/releases/latest";
const HELPER: &str = "/usr/libexec/clipshelf/install-update";
const MAX_DEB: usize = 64 << 20;

#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
}

/// "1.2.3" as numbers; None for anything else.
fn numbers(v: &str) -> Option<Vec<u32>> {
    let n: Vec<u32> = v
        .split('.')
        .map(|p| p.parse().ok().filter(|_| !p.is_empty() && p.len() < 6))
        .collect::<Option<_>>()?;
    (2..=4).contains(&n.len()).then_some(n)
}

pub fn newer(v: &str, than: &str) -> bool {
    matches!((numbers(v), numbers(than)), (Some(a), Some(b)) if a > b)
}

/// True when this copy came from the .deb package, so it can update itself.
pub fn can_install() -> bool {
    let exe = std::env::current_exe().ok();
    let from_usr = exe
        .as_ref()
        .map(|p| p.to_string_lossy().starts_with("/usr/"))
        .unwrap_or(false);
    from_usr && std::path::Path::new(HELPER).exists() && which("pkexec")
}

fn which(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(cmd).is_file()))
        .unwrap_or(false)
}

// ---- a minimal HTTPS client on GIO (no extra libraries) ---------------------

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn split_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("https://")?;
    Some(match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    })
}

fn request(url: &str, max: usize) -> Result<Answer, String> {
    let (host, path) = split_url(url).ok_or("not an https address")?;
    let client = gio::SocketClient::new();
    client.set_tls(true);
    client.set_timeout(30);
    let conn = client
        .connect_to_host(host, 443, gio::Cancellable::NONE)
        .map_err(|e| e.to_string())?;
    let q = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: ClipShelf/{NOW}\r\n\
         Accept: application/vnd.github+json, */*\r\nConnection: close\r\n\r\n"
    );
    conn.output_stream()
        .write_all(q.as_bytes(), gio::Cancellable::NONE)
        .map_err(|e| e.to_string())?;
    let input = conn.input_stream();
    let mut all = Vec::new();
    loop {
        let b = input
            .read_bytes(64 * 1024, gio::Cancellable::NONE)
            .map_err(|e| e.to_string())?;
        if b.is_empty() {
            break;
        }
        all.extend_from_slice(&b);
        if all.len() > max + 64 * 1024 {
            return Err("answer too large".into());
        }
    }
    let end = all
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("no headers")?;
    let head = String::from_utf8_lossy(&all[..end]).into_owned();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("bad status line")?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut a = Answer { status, headers, body: all[end + 4..].to_vec() };
    if a.header("transfer-encoding").map(|v| v.eq_ignore_ascii_case("chunked")) == Some(true) {
        a.body = unchunk(&a.body).ok_or("bad chunked body")?;
    }
    Ok(a)
}

fn unchunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n")?;
        let size_s = std::str::from_utf8(&b[..eol]).ok()?;
        let size = usize::from_str_radix(size_s.split(';').next()?.trim(), 16).ok()?;
        b = &b[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(b.get(..size)?);
        b = b.get(size + 2..)?;
    }
}

/// Follows up to five redirects (release files are served from another host).
fn get(url: &str, max: usize) -> Result<Vec<u8>, String> {
    let mut url = url.to_string();
    for _ in 0..5 {
        let a = request(&url, max)?;
        match a.status {
            200 => return Ok(a.body),
            301 | 302 | 303 | 307 | 308 => {
                url = a.header("location").ok_or("redirect without address")?.to_string();
            }
            s => return Err(format!("HTTP {s}")),
        }
    }
    Err("too many redirects".into())
}

// ---- checking and installing ------------------------------------------------

/// Asks GitHub for the latest release. Blocks: call it off the main thread.
///
/// It asks for the release page, as a browser would, and reads the version
/// from the address GitHub sends it on to (".../releases/tag/v1.2.3"). The web
/// page is used, not GitHub's API, because the API allows only 60 questions an
/// hour per internet address, which a shared office or school network can use
/// up.
pub fn latest() -> Result<Release, String> {
    let a = request(PAGE, 1 << 20)?;
    let to = a.header("location").ok_or_else(|| format!("HTTP {}", a.status))?;
    let v = to
        .split_once("/releases/tag/v")
        .ok_or("unexpected address")?
        .1
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_string();
    numbers(&v).ok_or("not a version number")?;
    Ok(Release { version: v })
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache")
        })
        .join("clipshelf")
}

/// Downloads and checks the package against the release's SHA256SUMS file.
/// Blocks: call it off the main thread.
pub fn download(r: &Release) -> Result<PathBuf, String> {
    let v = &r.version;
    let name = format!("clipshelf_{v}-1_amd64.deb");
    let sums = get(&format!("{FILES}/v{v}/SHA256SUMS"), 1 << 16)?;
    let sums = String::from_utf8_lossy(&sums);
    let want = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, f)| f.trim().trim_start_matches('*') == name)
        .map(|(h, _)| h.to_lowercase())
        .ok_or("the package is not listed in SHA256SUMS")?;
    let data = get(&format!("{FILES}/v{v}/{name}"), MAX_DEB)?;
    let got = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if got != want {
        return Err("the downloaded file does not match its checksum".into());
    }
    let dir = cache_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(&name);
    fs::write(&path, data).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Installs the package as administrator; the system asks for the password.
/// Ok(false): the user cancelled the password dialog.
pub fn install(deb: &PathBuf) -> Result<bool, String> {
    let st = Command::new("pkexec")
        .arg(HELPER)
        .arg(deb)
        .status()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(deb);
    match st.code() {
        Some(0) => Ok(true),
        Some(126) => Ok(false), // dialog dismissed
        c => Err(format!("installer exited with {c:?}")),
    }
}

/// The version we already notified about, so each release is announced once.
fn notified_file() -> PathBuf {
    crate::history::data_dir().join("update-notified")
}
pub fn already_notified(v: &str) -> bool {
    fs::read_to_string(notified_file()).map(|s| s.trim() == v).unwrap_or(false)
}
pub fn mark_notified(v: &str) {
    let _ = fs::write(notified_file(), format!("{v}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions() {
        assert!(newer("0.11.0", "0.10.3"));
        assert!(newer("1.0", "0.99.9"));
        assert!(!newer("0.10.3", "0.10.3"));
        assert!(!newer("0.10.2", "0.10.3"));
        assert!(!newer("garbage", "0.1.0"));
    }
    #[test]
    fn chunks() {
        assert_eq!(unchunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(), b"abcde");
    }
}

#[cfg(test)]
mod net {
    use super::*;
    // Needs the internet: cargo test -- --ignored
    #[test]
    #[ignore]
    fn downloads_a_release_file() {
        let d = get(&format!("{FILES}/v0.10.3/clipshelf_0.10.3-1_amd64.deb"), MAX_DEB).unwrap();
        let h: String = Sha256::digest(&d).iter().map(|b| format!("{b:02x}")).collect();
        println!("size {} sha256 {h}", d.len());
        assert!(d.starts_with(b"!<arch>"));
    }
}
