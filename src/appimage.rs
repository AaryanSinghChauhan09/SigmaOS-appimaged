//! AppImage integration — the appimaged daemon's real work.
//!
//! Detects type-2 AppImages (ELF + embedded SquashFS `hsqs`), extracts the
//! bundled `.desktop` file and icon via `unsquashfs -o <offset>`, writes a
//! desktop entry into the applications dir, and keeps a TSV registry so
//! `unintegrate`/`list`/`watch` work across invocations.
//!
//! Layout follows the freedesktop basedir spec:
//!   state/registry.tsv         integrated apps
//!   state/icons/<slug>.<ext>   extracted icons
//!   $XDG_DATA_HOME/applications/appimage-<slug>.desktop
//!   $XDG_DATA_HOME/applications/sigmaos-appimage-<slug>.desktop
//!
//! Override the state dir with `SIGMAOS_APPMAGED_DIR`.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

// ============================================================================
// ERRORS
// ============================================================================

#[derive(Debug)]
pub enum AppImageError {
    Io(io::Error),
    NotAppImage(PathBuf),
    MissingTool(&'static str),
    Unsquashfs(String),
    NoDesktopFile(PathBuf),
}

impl std::fmt::Display for AppImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::NotAppImage(p) => write!(f, "not an AppImage: {}", p.display()),
            Self::MissingTool(t) => write!(f, "required tool not found: {t}"),
            Self::Unsquashfs(m) => write!(f, "unsquashfs: {m}"),
            Self::NoDesktopFile(p) => write!(f, "no .desktop file inside {}", p.display()),
        }
    }
}

impl std::error::Error for AppImageError {}

impl From<io::Error> for AppImageError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

// ============================================================================
// DETECTION + SQUASHFS OFFSET
// ============================================================================

const SQFS_MAGIC: &[u8; 4] = b"hsqs";
const CHUNK: usize = 1 << 20; // 1 MiB
const OVERLAP: usize = 8;

/// True when `path` looks like a type-2 AppImage: ELF magic plus an
/// embedded SquashFS superblock somewhere after the ELF header.
pub fn is_appimage(path: &Path) -> bool {
    squashfs_offset(path).is_some()
}

/// Locate the embedded SquashFS by scanning for the `hsqs` magic in
/// overlapping chunks. Returns the byte offset of the superblock.
pub fn squashfs_offset(path: &Path) -> Option<u64> {
    let mut f = fs::File::open(path).ok()?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).ok()?;
    if &magic != b"\x7fELF" {
        return None;
    }
    let mut pos = 4u64;
    let mut tail = Vec::with_capacity(OVERLAP);
    loop {
        let mut buf = vec![0u8; CHUNK];
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        buf.truncate(n);
        let mut data = std::mem::take(&mut tail);
        data.extend_from_slice(&buf);
        if let Some(i) = data.windows(4).position(|w| w == SQFS_MAGIC) {
            return Some(pos + i as u64 - tail.len() as u64);
        }
        tail = data[data.len().saturating_sub(OVERLAP)..].to_vec();
        pos += n as u64;
        if n < CHUNK {
            return None;
        }
    }
}

/// Read `bytes_used` from the SquashFS superblock at `offset`.
fn squashfs_bytes_used(f: &mut fs::File, offset: u64) -> io::Result<u64> {
    f.seek(SeekFrom::Start(offset))?;
    let mut sb = [0u8; 48];
    f.read_exact(&mut sb)?;
    if &sb[0..4] != SQFS_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad squashfs magic",
        ));
    }
    Ok(u64::from_le_bytes(sb[40..48].try_into().unwrap()))
}

// ============================================================================
// UNSQUASHFS WRAPPERS
// ============================================================================

fn have_unsquashfs() -> Result<(), AppImageError> {
    // `unsquashfs -version` exits nonzero on some builds, so treat a
    // successful spawn (regardless of status) as "tool present".
    match Command::new("unsquashfs").arg("-version").output() {
        Ok(_) => Ok(()),
        Err(_) => Err(AppImageError::MissingTool("unsquashfs")),
    }
}

/// List paths inside the embedded squashfs. Returns paths relative to the
/// squashfs root (no `squashfs-root/` prefix).
fn list_contents(appimage: &Path, offset: u64) -> Result<Vec<String>, AppImageError> {
    have_unsquashfs()?;
    let out = Command::new("unsquashfs")
        .arg("-o")
        .arg(offset.to_string())
        .arg("-l")
        .arg(appimage)
        .output()
        .map_err(AppImageError::Io)?;
    if !out.status.success() {
        return Err(AppImageError::Unsquashfs(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut paths = Vec::new();
    for line in text.lines() {
        let p = line.trim();
        if p.is_empty() || p.starts_with("Parallel unsquashfs") || p.contains("version") {
            continue;
        }
        let p = p.strip_prefix("squashfs-root/").unwrap_or(p);
        if !p.is_empty() {
            paths.push(p.to_string());
        }
    }
    Ok(paths)
}

/// Extract specific paths from the embedded squashfs into `dest`.
fn extract_paths(
    appimage: &Path,
    offset: u64,
    dest: &Path,
    paths: &[String],
) -> Result<(), AppImageError> {
    have_unsquashfs()?;
    let mut cmd = Command::new("unsquashfs");
    cmd.arg("-f")
        .arg("-o")
        .arg(offset.to_string())
        .arg("-d")
        .arg(dest)
        .arg(appimage);
    for p in paths {
        cmd.arg(p);
    }
    let out = cmd.output().map_err(AppImageError::Io)?;
    if !out.status.success() {
        return Err(AppImageError::Unsquashfs(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

// ============================================================================
// DESKTOP FILE PARSING
// ============================================================================

/// Minimal `[Desktop Entry]` reader — enough for Name/Exec/Icon/Type.
#[derive(Debug, Default, Clone)]
pub struct DesktopEntry {
    pub name: String,
    pub exec: String,
    pub icon: String,
    pub entry_type: String,
}

pub fn parse_desktop(text: &str) -> DesktopEntry {
    let mut e = DesktopEntry::default();
    let mut in_entry = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line.eq_ignore_ascii_case("[desktop entry]");
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "Name" => e.name = v.to_string(),
            "Exec" => e.exec = v.to_string(),
            "Icon" => e.icon = v.to_string(),
            "Type" => e.entry_type = v.to_string(),
            _ => {}
        }
    }
    e
}

// ============================================================================
// STATE DIR + REGISTRY
// ============================================================================

/// `~/.local/share/sigmaos-appimaged` (XDG-aware, env-overridable).
pub fn state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("SIGMAOS_APPMAGED_DIR") {
        return PathBuf::from(d);
    }
    let base = std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("sigmaos-appimaged")
}

fn registry_path() -> PathBuf {
    state_dir().join("registry.tsv")
}

/// One integrated AppImage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEntry {
    pub slug: String,
    pub appimage: PathBuf,
    pub desktop_file: PathBuf,
    pub icon: Option<PathBuf>,
    pub mtime_secs: u64,
}

pub fn load_registry() -> Vec<RegistryEntry> {
    let Ok(text) = fs::read_to_string(registry_path()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        out.push(RegistryEntry {
            slug: f[0].to_string(),
            appimage: PathBuf::from(f[1]),
            desktop_file: PathBuf::from(f[2]),
            icon: if f[3].is_empty() {
                None
            } else {
                Some(PathBuf::from(f[3]))
            },
            mtime_secs: f.get(4).and_then(|s| s.parse().ok()).unwrap_or(0),
        });
    }
    out
}

fn save_registry(entries: &[RegistryEntry]) -> io::Result<()> {
    let dir = state_dir();
    fs::create_dir_all(&dir)?;
    let mut text = String::new();
    for e in entries {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            e.slug,
            e.appimage.display(),
            e.desktop_file.display(),
            e.icon
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            e.mtime_secs
        ));
    }
    let mut f = fs::File::create(registry_path())?;
    f.write_all(text.as_bytes())
}

fn slug_for(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "app".into());
    let slug: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    slug.trim_matches('-').to_string()
}

fn mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn applications_dir() -> PathBuf {
    std::env::var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/share"))
        })
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("applications")
}

// ============================================================================
// INTEGRATE / UNINTEGRATE
// ============================================================================

/// Choose the best .desktop path: shallowest, then shortest name.
fn pick_desktop(paths: &[String]) -> Option<String> {
    paths
        .iter()
        .filter(|p| p.ends_with(".desktop"))
        .min_by_key(|p| (p.matches('/').count(), p.len()))
        .cloned()
}

/// Choose an icon: prefer hicolor PNG under share/icons, then any image at
/// shallow depth. Returns the squashfs-relative path.
fn pick_icon(paths: &[String]) -> Option<String> {
    let is_img = |p: &str| {
        p.ends_with(".png") || p.ends_with(".svg") || p.ends_with(".xpm") || p.ends_with(".svgz")
    };
    paths
        .iter()
        .filter(|p| {
            is_img(p)
                && (p.contains("/icons/") || p.starts_with("usr/share/icons") || !p.contains('/'))
        })
        .min_by_key(|p| (p.matches('/').count(), p.len()))
        .cloned()
        .or_else(|| paths.iter().find(|p| is_img(p)).cloned())
}

/// Integrate one AppImage: extract .desktop + icon, write the desktop entry,
/// update the registry. Idempotent — re-integrating replaces the entry.
pub fn integrate(appimage: &Path) -> Result<RegistryEntry, AppImageError> {
    let canon = appimage
        .canonicalize()
        .unwrap_or_else(|_| appimage.to_path_buf());
    if !canon.is_file() {
        return Err(AppImageError::Io(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}", canon.display()),
        )));
    }
    let offset =
        squashfs_offset(&canon).ok_or_else(|| AppImageError::NotAppImage(canon.clone()))?;
    let mut f = fs::File::open(&canon)?;
    let _size = squashfs_bytes_used(&mut f, offset).unwrap_or(0);

    let contents = list_contents(&canon, offset)?;
    let desktop_rel =
        pick_desktop(&contents).ok_or_else(|| AppImageError::NoDesktopFile(canon.clone()))?;
    let icon_rel = pick_icon(&contents);

    // Extract into a per-slug staging dir.
    let slug = slug_for(&canon);
    let stage = state_dir().join("extracted").join(&slug);
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    fs::create_dir_all(&stage)?;
    let mut to_extract = vec![desktop_rel.clone()];
    if let Some(i) = &icon_rel {
        to_extract.push(i.clone());
    }
    extract_paths(&canon, offset, &stage, &to_extract)?;

    // Locate the extracted desktop file (unsquashfs may add no prefix, but be safe).
    let desktop_path = find_named(&stage, &desktop_rel)
        .or_else(|| {
            fs::read_dir(&stage)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().map(|x| x == "desktop").unwrap_or(false))
        })
        .ok_or_else(|| AppImageError::NoDesktopFile(canon.clone()))?;
    let desktop_text = fs::read_to_string(&desktop_path)?;
    let entry = parse_desktop(&desktop_text);

    // Copy the icon into the state dir for a stable path.
    let icon_abs = icon_rel.and_then(|rel| {
        find_named(&stage, &rel).map(|p| {
            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_string())
                .unwrap_or_else(|| "png".into());
            let dest = state_dir().join("icons").join(format!("{slug}.{ext}"));
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::copy(&p, &dest);
            dest
        })
    });

    // Write the desktop entry.
    let apps = applications_dir();
    fs::create_dir_all(&apps)?;
    let desktop_out = apps.join(format!("appimage-{slug}.desktop"));
    let name = if entry.name.is_empty() {
        slug.clone()
    } else {
        entry.name
    };
    let exec = if entry.exec.is_empty() {
        canon.display().to_string()
    } else {
        // Replace Exec's program token with the canonical AppImage path so the
        // entry launches this exact file even if the bundled name differs.
        let mut it = entry.exec.split_whitespace();
        match it.next() {
            Some(_) => format!("{} {}", canon.display(), it.collect::<Vec<_>>().join(" ")),
            None => canon.display().to_string(),
        }
    };
    let icon = icon_abs
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| canon.display().to_string());
    let mut text = String::from("[Desktop Entry]\nType=Application\n");
    text.push_str(&format!("Name={name}\nExec={exec}\nIcon={icon}\n"));
    text.push_str("Categories=Utility;\n");
    fs::write(&desktop_out, text)?;

    let mtime = mtime_secs(&canon);
    let rec = RegistryEntry {
        slug,
        appimage: canon,
        desktop_file: desktop_out,
        icon: icon_abs,
        mtime_secs: mtime,
    };

    let mut reg = load_registry();
    reg.retain(|e| e.slug != rec.slug && e.appimage != rec.appimage);
    reg.push(rec.clone());
    save_registry(&reg)?;
    Ok(rec)
}

/// Find `rel` under `root`, tolerating a `squashfs-root/` prefix level.
fn find_named(root: &Path, rel: &str) -> Option<PathBuf> {
    let direct = root.join(rel);
    if direct.is_file() {
        return Some(direct);
    }
    for cand in [
        root.join("squashfs-root").join(rel),
        root.join(Path::new(rel).file_name()?),
    ] {
        if cand.is_file() {
            return Some(cand);
        }
    }
    // Deepest fallback: walk for a matching file name.
    let name = Path::new(rel).file_name()?;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name() == Some(name) {
                return Some(p);
            }
        }
    }
    None
}

/// Remove an integrated app by slug or AppImage path.
pub fn unintegrate(key: &str) -> Result<bool, AppImageError> {
    let mut reg = load_registry();
    let before = reg.len();
    let mut removed = Vec::new();
    reg.retain(|e| {
        let hit = e.slug == key || e.appimage == Path::new(key) || e.appimage.ends_with(key);
        if hit {
            removed.push(e.clone());
        }
        !hit
    });
    if reg.len() == before {
        return Ok(false);
    }
    for e in &removed {
        let _ = fs::remove_file(&e.desktop_file);
        if let Some(icon) = &e.icon {
            let _ = fs::remove_file(icon);
        }
        let _ = fs::remove_dir_all(state_dir().join("extracted").join(&e.slug));
    }
    save_registry(&reg)?;
    Ok(true)
}

pub fn list_integrated() -> Vec<RegistryEntry> {
    load_registry()
}

/// Per-file outcome of `integrate_dir`.
pub type IntegrateOutcome = (PathBuf, Result<RegistryEntry, AppImageError>);

/// Integrate every `*.AppImage`/`*.appimage` in `dir` (non-recursive).
pub fn integrate_dir(dir: &Path) -> Result<Vec<IntegrateOutcome>, AppImageError> {
    let rd = fs::read_dir(dir).map_err(AppImageError::Io)?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !(name.ends_with(".appimage") || name.ends_with(".appimage.zsync")) {
            continue;
        }
        if name.ends_with(".zsync") {
            continue;
        }
        out.push((p.clone(), integrate(&p)));
    }
    Ok(out)
}

/// Watch `dir`, integrating new or updated AppImages every `interval`.
/// Runs until the process is killed; returns the number integrated on the
/// first pass for testability via `watch_once`.
pub fn watch_once(dir: &Path) -> Result<Vec<String>, AppImageError> {
    let mut done = Vec::new();
    for (p, res) in integrate_dir(dir)? {
        match res {
            Ok(rec) => done.push(format!(
                "integrated {} -> {}",
                p.display(),
                rec.desktop_file.display()
            )),
            Err(e) => done.push(format!("skip {}: {e}", p.display())),
        }
    }
    Ok(done)
}

pub fn watch(dir: &Path, interval: Duration) -> ! {
    loop {
        let _ = watch_once(dir);
        std::thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_desktop_entry() {
        // Arrange
        let text = "[Desktop Entry]\nType=Application\nName=Foo Bar\nExec=foo --flag %U\nIcon=foo\nX-GNOME-FullName=Foo\n";

        // Act
        let e = parse_desktop(text);

        // Assert
        assert_eq!(e.name, "Foo Bar");
        assert_eq!(e.exec, "foo --flag %U");
        assert_eq!(e.icon, "foo");
        assert_eq!(e.entry_type, "Application");
    }

    #[test]
    fn test_slug_for() {
        // Arrange + Act + Assert
        assert_eq!(slug_for(Path::new("/x/My App-1.2.AppImage")), "My-App-1-2");
        assert_eq!(slug_for(Path::new("/x/simple.AppImage")), "simple");
    }

    #[test]
    fn test_not_appimage_rejected() {
        // Arrange
        let dir = std::env::temp_dir();
        let f = dir.join(format!("notapp-{}.bin", std::process::id()));
        fs::write(&f, b"not an elf").unwrap();

        // Act + Assert
        assert!(!is_appimage(&f));
        assert!(matches!(integrate(&f), Err(AppImageError::NotAppImage(_))));
        let _ = fs::remove_file(&f);
    }
}
