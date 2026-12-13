//! Provider covers converted to PNG in the managed cache, and Steam's CDN portraits

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use image::ImageFormat;

use crate::providers::{generic, get_file_time, weakly_canonical};
use crate::state;
use crate::steam::Game;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const MAX_REMOTE_BYTES: usize = 16 * 1024 * 1024;
const FULL_PORTRAIT: (u32, u32) = (600, 900);

/// Reads a desktop user's file as them on Windows
fn read_as_user<T: Default>(read: impl FnOnce() -> T) -> T {
    #[cfg(windows)]
    return crate::steam::user_scope::read(read);
    #[cfg(not(windows))]
    read()
}

fn is_valid_png(path: &Path) -> bool {
    let mut signature = [0; 8];
    fs::File::open(path)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut signature))
        .is_ok()
        && signature == PNG_SIGNATURE
}

fn get_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || !bytes.starts_with(PNG_SIGNATURE) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let read = |offset: usize| u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let (width, height) = (read(16), read(20));
    (width > 0 && height > 0 && width <= i32::MAX as u32 && height <= i32::MAX as u32)
        .then_some((width, height))
}

/// Whether the chunks are complete with valid CRCs up to a final IEND
fn is_valid_png_bytes(bytes: &[u8]) -> bool {
    if !bytes.starts_with(PNG_SIGNATURE) {
        return false;
    }
    let mut offset = PNG_SIGNATURE.len();
    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        if length > bytes.len() - offset - 12 {
            return false;
        }
        let crc = u32::from_be_bytes(
            bytes[offset + 8 + length..offset + 12 + length]
                .try_into()
                .unwrap(),
        );
        if crc32fast::hash(&bytes[offset + 4..offset + 8 + length]) != crc {
            return false;
        }
        let end = &bytes[offset + 4..offset + 8] == b"IEND";
        offset += length + 12;
        if end {
            return length == 0 && offset == bytes.len();
        }
    }
    false
}

/// The path, size and modification time of a source, compared with the cache's sidecar
fn get_fingerprint(source: &Path) -> Option<String> {
    if !source.is_file() {
        return None;
    }
    let canonical = weakly_canonical(source)?;
    let size = fs::metadata(&canonical).ok()?.len();
    let mtime = get_file_time(&canonical)?;
    Some(format!(
        "version=1\npath={}\nsize={size}\nmtime={mtime}\n",
        generic(&canonical)
    ))
}

fn read_fingerprint(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let field = |key: &str| {
        text.lines()
            .filter_map(|line| line.strip_prefix(key))
            .next_back()
            .map(str::to_owned)
    };
    let path = field("path=").filter(|path| !path.is_empty())?;
    let size: u64 = field("size=").map_or(Some(0), |size| size.parse().ok())?;
    let mtime = field("mtime=").unwrap_or_else(|| "0".into());
    Some(format!(
        "version=1\npath={path}\nsize={size}\nmtime={mtime}\n"
    ))
}

fn get_sidecar(output: &Path) -> PathBuf {
    format!("{}.meta", output.display()).into()
}

/// The image's dimensions from its header, for PNG, WebP and JPEG
fn probe_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(fs::File::open(path).ok()?, 1024 * 1024),
        &mut bytes,
    )
    .ok()?;
    if bytes.starts_with(PNG_SIGNATURE) && bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
        return get_png_dimensions(&bytes);
    }
    image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

fn guess_format(path: &Path, bytes: &[u8]) -> Option<ImageFormat> {
    // Steam occasionally leaves a stale extension while replacing cache
    // files. Prefer the actual signature so a test/provider fixture and the
    // downloaded cache are validated consistently after an atomic rename.
    if bytes.starts_with(PNG_SIGNATURE) {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::WebP);
    }
    match path
        .extension()?
        .to_string_lossy()
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "png" => Some(ImageFormat::Png),
        "webp" => Some(ImageFormat::WebP),
        _ => None,
    }
}

fn convert_to_png(source: &Path, bytes: &[u8]) -> Option<Vec<u8>> {
    let format = guess_format(source, bytes)?;
    // A validated PNG is already in the client format
    if format == ImageFormat::Png {
        return is_valid_png_bytes(bytes).then(|| bytes.to_vec());
    }
    let image = image::load_from_memory_with_format(bytes, format)
        .ok()?
        .into_rgba8();
    let mut output = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut output), ImageFormat::Png)
        .ok()?;
    Some(output)
}

fn is_full_portrait(source: &Path) -> bool {
    probe_dimensions(source).is_some_and(|(w, h)| w >= FULL_PORTRAIT.0 && h >= FULL_PORTRAIT.1)
}

fn has_recent_failure(marker: &Path) -> bool {
    fs::metadata(marker)
        .and_then(|m| m.modified())
        .ok()
        .filter(|_| marker.is_file())
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < Duration::from_secs(10 * 60))
}

enum Fetched {
    Bytes(Vec<u8>),
    NotFound,
    Failed,
}

fn fetch(url: &str) -> Fetched {
    let tls = ureq::tls::TlsConfig::builder()
        .unversioned_rustls_crypto_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .build();
    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(Some(Duration::from_secs(3)))
        .timeout_global(Some(Duration::from_secs(10)))
        .user_agent("Vibeshine-Steam-Artwork/1.0")
        .build()
        .new_agent();
    let Ok(mut response) = agent.get(url).call() else {
        return Fetched::Failed;
    };
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_REMOTE_BYTES as u64)
        .read_to_vec();
    match body {
        Ok(_) if status == 404 => Fetched::NotFound,
        Ok(body) if (200..300).contains(&status) && !body.is_empty() => Fetched::Bytes(body),
        _ => Fetched::Failed,
    }
}

/// Newer apps publish artwork only under a content-hash directory, so the fixed CDN path 404s.
/// Steam caches them locally as <appid>/<hash>/<file>, and the CDN serves <file>_2x.jpg from
/// the same hash directory.
fn get_hashed_portrait_url(app_id: u32, local: &Path) -> Option<String> {
    let hash = local.parent()?.file_name()?.to_string_lossy();
    let stem = local.file_stem()?.to_string_lossy();
    (hash.len() == 40
        && hash.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        && (stem == "library_600x900" || stem == "library_capsule"))
        .then(|| format!("https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{app_id}/{hash}/{stem}_2x.jpg"))
}

fn get_remote_portrait(app_id: u32, local: &Path, appdata: &Path) -> Option<PathBuf> {
    if app_id == 0 {
        return None;
    }
    let hashed = get_hashed_portrait_url(app_id, local);
    let base = appdata
        .join("covers")
        .join(format!("steam_{app_id}_600x900_2x.jpg"));
    // Never reuse an app-ID-only cache for a content-hashed source: it may
    // have been populated by a different hash under an earlier build.
    let cache: PathBuf = match &hashed {
        None => base,
        Some(_) => {
            let hash = local
                .parent()
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy();
            let stem = local.file_stem().unwrap_or_default().to_string_lossy();
            format!("{}.{hash}.{stem}", base.display()).into()
        }
    };
    let failure = PathBuf::from(format!("{}.failed", cache.display()));
    let _ = fs::create_dir_all(cache.parent()?);
    // Hash-scoped paths also scope failures; a new source can retry immediately.
    if cache.is_file() && is_full_portrait(&cache) {
        return Some(cache);
    }
    if has_recent_failure(&failure) {
        return None;
    }
    let url = format!(
        "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{app_id}/library_600x900_2x.jpg"
    );
    let mut fetched = fetch(&url);
    if let (Fetched::NotFound, Some(hashed)) = (&fetched, &hashed) {
        fetched = fetch(hashed);
    }
    let valid = match &fetched {
        Fetched::Bytes(bytes) => convert_to_png(&cache, bytes)
            .and_then(|png| get_png_dimensions(&png))
            .is_some_and(|(w, h)| w >= FULL_PORTRAIT.0 && h >= FULL_PORTRAIT.1),
        _ => false,
    };
    match fetched {
        Fetched::Bytes(bytes)
            if valid && state::write_file(&cache.to_string_lossy(), &bytes).is_ok() =>
        {
            let _ = fs::remove_file(&failure);
            Some(cache)
        }
        _ => {
            let _ = state::write_file(&failure.to_string_lossy(), b"1");
            None
        }
    }
}

/// Converts a local provider image to PNG at `output`, reusing it while the source's
/// fingerprint matches its sidecar. Returns the output, or None for a missing or invalid source.
pub fn sync_to(source: &Path, output: &Path, trusted: bool) -> Option<PathBuf> {
    let read =
        |read: &dyn Fn() -> Option<Vec<u8>>| if trusted { read() } else { read_as_user(read) };
    let sidecar = get_sidecar(output);
    let Some(fingerprint) = read(&|| get_fingerprint(source).map(String::into_bytes)) else {
        let _ = fs::remove_file(&sidecar);
        return None;
    };
    let _ = fs::create_dir_all(output.parent()?);
    if output.is_file()
        && is_valid_png(output)
        && read_fingerprint(&sidecar).is_some_and(|f| f.as_bytes() == fingerprint)
    {
        return Some(output.into());
    }
    let bytes = read(&|| fs::read(source).ok()).unwrap_or_default();
    let converted = (!bytes.is_empty())
        .then(|| convert_to_png(source, &bytes))
        .flatten();
    if converted.is_none_or(|png| state::write_file(&output.to_string_lossy(), &png).is_err()) {
        let _ = fs::remove_file(&sidecar);
        return None;
    }
    let _ = state::write_file(&sidecar.to_string_lossy(), &fingerprint);
    Some(output.into())
}

/// Sets the games' client-compatible covers: Steam's local portrait, or the CDN's 600x900 one
/// when that's smaller, converted to PNG in appdata/covers
pub fn prepare_steam(games: &mut [Game], appdata: &str) {
    let appdata = Path::new(appdata);
    for game in games {
        game.artwork_client_path.clear();
        let mut source = if game.artwork_path.as_os_str().is_empty() {
            game.boxart_path.clone()
        } else {
            game.artwork_path.clone()
        };
        let covers = appdata.join("covers");
        if !game.session_artwork_revision.is_empty() {
            let output = covers.join(format!("steam_{}_local.png", game.app_id));
            source = get_session_cover(
                "steam",
                game.app_id.into(),
                &game.session_artwork_revision,
                &output,
            );
        }
        // Steam's local library_600x900.jpg is commonly 300x450. Never upscale
        // it: use the official fixed-origin 600x900 CDN asset when available,
        // retaining the local image as an offline fallback.
        let mut effective = source.clone();
        if (source.as_os_str().is_empty() || !read_as_user(|| is_full_portrait(&source)))
            && let Some(remote) = get_remote_portrait(game.app_id, &game.artwork_path, appdata)
        {
            effective = remote;
        }
        // Keep the last converted cover through transient Steam cache/CDN failures.
        let cached = covers.join(format!("steam_{}.png", game.app_id));
        if cached.is_file() && fs::read(&cached).is_ok_and(|bytes| is_valid_png_bytes(&bytes)) {
            game.artwork_client_path = cached.clone();
        }
        if effective.as_os_str().is_empty() {
            continue;
        }
        if !game.session_artwork_revision.is_empty() && effective == source {
            // This PNG was already converted by the session worker. Do not run
            // desktop-user image decoders again inside the machine host.
            game.artwork_client_path = source;
            continue;
        }
        // Only our fixed-origin CDN cache is a trusted service-owned source.
        // User Steam paths are read under their user's token; cache writes happen
        // after that scope ends so protected appdata permissions remain intact.
        if let Some(client) = sync_to(&effective, &cached, effective != source) {
            game.artwork_client_path = client;
        }
    }
}

/// The scanner's PNG of a desktop user's image
#[cfg(target_os = "linux")]
pub fn export_png(source: &Path) -> Option<Vec<u8>> {
    let bytes = read_as_user(|| {
        let size = fs::metadata(source)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        size.filter(|size| *size <= MAX_REMOTE_BYTES as u64)
            .and_then(|_| fs::read(source).ok())
            .unwrap_or_default()
    });
    convert_to_png(source, &bytes).filter(|png| !bytes.is_empty() && png.len() <= MAX_REMOTE_BYTES)
}

/// The cover the session scanner exported for the revision, kept at `output`. Only the dropped
/// session UID opens the source.
pub fn get_session_cover(provider: &str, id: u64, revision: &str, output: &Path) -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        if revision.is_empty() || id == 0 || (provider != "steam" && provider != "lutris") {
            return PathBuf::new();
        }
        let marker = format!("{}.session-meta", output.display());
        let previous = fs::read(&marker).unwrap_or_default();
        let previous = previous.split(|&c| c == b'\n').next().unwrap_or_default();
        if previous == revision.as_bytes() && output.is_file() && is_valid_png(output) {
            return output.into();
        }
        let request = format!("provider-{provider}-artwork:{id}");
        let bytes = crate::provider_scan::capture_command(
            Path::new(crate::steam::SESSION_EXEC),
            &request,
            MAX_REMOTE_BYTES,
        );
        let imported = bytes.is_some_and(|bytes| {
            is_valid_png_bytes(&bytes)
                && get_png_dimensions(&bytes).is_some_and(|(w, h)| w <= 4096 && h <= 4096)
                && fs::create_dir_all(output.parent().unwrap_or(Path::new(""))).is_ok()
                && state::write_file(&output.to_string_lossy(), &bytes).is_ok()
        });
        if imported {
            let _ = state::write_file(&marker, revision.as_bytes());
            return output.into();
        }
        // A transient session transition must not discard the last usable cover.
        if output.is_file() && is_valid_png(output) {
            return output.into();
        }
    }
    let _ = (provider, id, revision, output);
    PathBuf::new()
}
