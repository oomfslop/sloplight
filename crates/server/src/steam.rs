//! Steam library discovery, launch commands, catalog sync and the web UI's Steam endpoints

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::artwork;
use crate::providers::{self, AutoSync, Exclusion, Tracker, generic, weakly_canonical};

#[derive(Default, Clone, Debug)]
pub struct Node {
    pub value: String,
    pub children: Vec<(String, Node)>,
}

impl Node {
    pub fn find(&self, key: &str) -> Option<&Node> {
        self.children.iter().find(|(k, _)| k == key).map(|(_, n)| n)
    }

    fn find_ci(&self, key: &str) -> Option<&Node> {
        self.children
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, n)| n)
    }

    fn number(&self, key: &str) -> Option<u64> {
        parse_stoull(&self.find(key)?.value)
    }
}

fn is_space(c: u8) -> bool {
    c == b' ' || (b'\t'..=b'\r').contains(&c)
}

/// Like std::stoull over the whole text: leading spaces, an optional sign and digits
fn parse_stoull(text: &str) -> Option<u64> {
    let text = text.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let value: u64 = digits.parse().ok()?;
    Some(if negative {
        value.wrapping_neg()
    } else {
        value
    })
}

/// Like std::from_chars into a u32: digits only, the whole text
#[cfg(target_os = "linux")]
pub fn parse_u32(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

struct Lexer<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Lexer<'_> {
    fn skip_whitespace(&mut self) {
        while self.pos < self.s.len() {
            if is_space(self.s[self.pos]) {
                self.pos += 1;
            } else if self.s[self.pos..].starts_with(b"//") {
                self.pos += 2;
                while self.pos < self.s.len() && self.s[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn token(&mut self) -> Option<String> {
        self.skip_whitespace();
        if self.pos >= self.s.len() || matches!(self.s[self.pos], b'{' | b'}') {
            return None;
        }
        let mut out = Vec::new();
        if self.s[self.pos] == b'"' {
            self.pos += 1;
            while self.pos < self.s.len() {
                let c = self.s[self.pos];
                self.pos += 1;
                if c == b'"' {
                    break;
                }
                if c == b'\\' && self.pos < self.s.len() {
                    let escaped = self.s[self.pos];
                    self.pos += 1;
                    out.push(match escaped {
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'r' => b'\r',
                        other => other,
                    });
                } else {
                    out.push(c);
                }
            }
        } else {
            let begin = self.pos;
            while self.pos < self.s.len()
                && !is_space(self.s[self.pos])
                && !matches!(self.s[self.pos], b'{' | b'}')
            {
                self.pos += 1;
            }
            out.extend_from_slice(&self.s[begin..self.pos]);
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    }

    fn parse_body(&mut self, out: &mut Node, stop_at_brace: bool) {
        loop {
            self.skip_whitespace();
            if self.pos >= self.s.len() {
                return;
            }
            if stop_at_brace && self.s[self.pos] == b'}' {
                self.pos += 1;
                return;
            }
            let Some(key) = self.token() else {
                // A stray brace cannot form a valid pair. Always consume it so a
                // malformed localconfig cannot stall Steam discovery indefinitely.
                if self.pos < self.s.len() && matches!(self.s[self.pos], b'{' | b'}') {
                    self.pos += 1;
                }
                continue;
            };
            self.skip_whitespace();
            if self.pos < self.s.len() && self.s[self.pos] == b'{' {
                self.pos += 1;
                let mut child = Node::default();
                self.parse_body(&mut child, true);
                out.children.push((key, child));
            } else {
                let value = self.token().unwrap_or_default();
                out.children.push((
                    key,
                    Node {
                        value,
                        ..Node::default()
                    },
                ));
            }
        }
    }
}

/// Parses Valve's KeyValues text. Malformed trailing input is ignored after valid entries.
pub fn parse_vdf(contents: &[u8]) -> Node {
    let mut root = Node::default();
    Lexer {
        s: contents,
        pos: 0,
    }
    .parse_body(&mut root, false);
    root
}

/// Like reading a file through a text-mode ifstream, which drops the carriage returns of
/// Windows line ends
fn read_text(path: &Path) -> Option<Vec<u8>> {
    let content = fs::read(path).ok()?;
    Some(if cfg!(windows) {
        let mut text = Vec::with_capacity(content.len());
        for (i, &c) in content.iter().enumerate() {
            if c != b'\r' || content.get(i + 1) != Some(&b'\n') {
                text.push(c);
            }
        }
        text
    } else {
        content
    })
}

fn read_vdf(path: &Path) -> Node {
    read_text(path)
        .map(|text| parse_vdf(&text))
        .unwrap_or_default()
}

#[derive(Default, Clone, Debug)]
pub struct Game {
    pub app_id: u32,
    /// Opaque local-art revision supplied by the session-user scanner
    pub session_artwork_revision: String,
    pub stable_id: String,
    pub name: String,
    pub install_dir: PathBuf,
    pub library_path: PathBuf,
    pub icon_path: PathBuf,
    pub header_path: PathBuf,
    pub portrait_path: PathBuf,
    pub boxart_path: PathBuf,
    pub artwork_path: PathBuf,
    pub artwork_client_path: PathBuf,
    pub artwork_format: String,
    pub app_type: String,
    launch_executable: PathBuf,
    launch_working_dir: PathBuf,
    proton_path: PathBuf,
    proton_runtime_path: PathBuf,
    steam_client_path: PathBuf,
    compatdata_path: PathBuf,
    launch_arguments: String,
    launch_options: String,
    launch_os: String,
    pub installed: bool,
    pub last_played: u64,
    pub playtime_minutes: u64,
    pub state_flags: u32,
    pub last_updated: u64,
}

impl Game {
    pub fn new(app_id: u32) -> Self {
        Game {
            app_id,
            stable_id: format!("steam:{app_id}"),
            ..Game::default()
        }
    }

    #[cfg(target_os = "linux")]
    pub fn is_proton(&self) -> bool {
        self.launch_os == "windows"
    }

    #[cfg(target_os = "linux")]
    pub fn get_working_dir(&self) -> String {
        generic(&self.launch_working_dir)
    }

    fn set_artwork(&mut self, art: Artwork) {
        self.artwork_path = [&art.portrait, &art.header, &art.icon]
            .into_iter()
            .find(|path| !path.as_os_str().is_empty())
            .cloned()
            .unwrap_or_default();
        self.boxart_path = art.portrait.clone();
        self.portrait_path = art.portrait;
        self.artwork_format = art.format;
        self.icon_path = art.icon;
        self.header_path = art.header;
    }
}

fn steamapps_for(root: &Path) -> Option<PathBuf> {
    if root.file_name().is_some_and(|name| name == "steamapps") && root.is_dir() {
        return Some(root.into());
    }
    if root.join("libraryfolders.vdf").is_file() {
        return Some(root.into());
    }
    let apps = root.join("steamapps");
    apps.is_dir().then_some(apps)
}

fn add_root(roots: &mut Vec<PathBuf>, root: PathBuf) {
    if root.as_os_str().is_empty() {
        return;
    }
    let Some(root) = weakly_canonical(&root).filter(|root| root.exists()) else {
        return;
    };
    if !roots.contains(&root) {
        roots.push(root);
    }
}

fn first_existing(dirs: &[PathBuf], app_id: u32, suffixes: &[String]) -> Option<PathBuf> {
    dirs.iter()
        .flat_map(|dir| {
            suffixes
                .iter()
                .map(move |s| dir.join(format!("{app_id}{s}")))
        })
        .find(|path| path.is_file())
}

fn first_nested_existing(dirs: &[PathBuf], app_id: u32, names: &[String]) -> Option<PathBuf> {
    dirs.iter()
        .flat_map(|dir| {
            names
                .iter()
                .map(move |n| dir.join(app_id.to_string()).join(n))
        })
        .find(|path| path.is_file())
}

fn first_hashed_nested_existing(
    dirs: &[PathBuf],
    app_id: u32,
    names: &[String],
) -> Option<PathBuf> {
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir.join(app_id.to_string())) else {
            continue;
        };
        let mut asset_dirs: Vec<PathBuf> = entries
            .map_while(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        asset_dirs.sort();
        for asset_dir in asset_dirs {
            if let Some(path) = names
                .iter()
                .map(|n| asset_dir.join(n))
                .find(|p| p.is_file())
            {
                return Some(path);
            }
        }
    }
    None
}

#[derive(Default)]
struct Artwork {
    portrait: PathBuf,
    header: PathBuf,
    icon: PathBuf,
    format: String,
}

fn find_artwork(app_id: u32, library: &Path, steam_roots: &[PathBuf]) -> Artwork {
    let mut cache = Vec::new();
    let mut grid = Vec::new();
    for root in std::iter::once(library).chain(steam_roots.iter().map(PathBuf::as_path)) {
        if root.as_os_str().is_empty() {
            continue;
        }
        cache.push(root.join("appcache/librarycache"));
        cache.push(root.join("librarycache"));
        if let Ok(users) = fs::read_dir(root.join("userdata")) {
            for user in users.map_while(Result::ok) {
                if user.path().is_dir() {
                    grid.push(user.path().join("config/grid"));
                }
            }
        }
    }
    let exts = |name: &str| {
        ["jpg", "png", "webp"]
            .map(|ext| format!("{name}.{ext}"))
            .to_vec()
    };
    let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    // New librarycache artwork is preferred because it is Steam's canonical
    // portrait cover. Steam's _2x asset is the only local variant that is
    // normally 600x900; check every cache directory for it before considering
    // the older 300x450 files. User grid art is a useful fallback for custom
    // artwork.
    let portrait = first_existing(&cache, app_id, &exts("_library_600x900_2x"))
        .or_else(|| first_nested_existing(&cache, app_id, &exts("library_600x900_2x")))
        .or_else(|| first_existing(&cache, app_id, &exts("_library_600x900")))
        .or_else(|| first_nested_existing(&cache, app_id, &exts("library_600x900")))
        // Current Steam clients key cached store assets by their content hash:
        // <appid>/<hash>/library_capsule.jpg, or library_600x900.jpg for newer
        // apps. Both are the portrait cover (normally 300x450 locally).
        .or_else(|| {
            let names = [exts("library_capsule"), exts("library_600x900")].concat();
            first_hashed_nested_existing(&cache, app_id, &names)
        })
        .or_else(|| {
            first_existing(
                &grid,
                app_id,
                &names(&["p.png", "p.jpg", "_p.png", "_p.jpg"]),
            )
        })
        .unwrap_or_default();
    let header = first_existing(&cache, app_id, &exts("_header"))
        .or_else(|| first_nested_existing(&cache, app_id, &exts("header")))
        .or_else(|| first_hashed_nested_existing(&cache, app_id, &exts("library_header")))
        .or_else(|| first_existing(&grid, app_id, &names(&["_hero.png", "_hero.jpg"])))
        .unwrap_or_default();
    let icon = first_existing(&cache, app_id, &exts("_icon"))
        .or_else(|| first_nested_existing(&cache, app_id, &exts("icon")))
        .or_else(|| first_existing(&grid, app_id, &names(&["_icon.png", "_icon.jpg", ".png"])))
        .unwrap_or_default();
    let format = [&portrait, &header, &icon]
        .into_iter()
        .find(|path| !path.as_os_str().is_empty())
        .and_then(|path| path.extension())
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    Artwork {
        portrait,
        header,
        icon,
        format,
    }
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, ()> {
    Ok(u32::from_le_bytes(
        data.get(offset..offset + 4).ok_or(())?.try_into().unwrap(),
    ))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, ()> {
    Ok(u64::from_le_bytes(
        data.get(offset..offset + 8).ok_or(())?.try_into().unwrap(),
    ))
}

fn read_cstring(data: &[u8], offset: &mut usize, end: usize) -> Result<String, ()> {
    let begin = *offset;
    let length = data[begin..end].iter().position(|&c| c == 0).ok_or(())?;
    *offset += length + 1;
    Ok(String::from_utf8_lossy(&data[begin..begin + length]).into_owned())
}

fn parse_binary_vdf(
    data: &[u8],
    offset: &mut usize,
    end: usize,
    keys: &[String],
) -> Result<Node, ()> {
    let mut result = Node::default();
    while *offset < end {
        let kind = data[*offset];
        *offset += 1;
        if kind == 0x08 {
            return Ok(result);
        }
        let key = keys.get(read_u32(data, *offset)? as usize).ok_or(())?;
        *offset += 4;
        let mut value = Node::default();
        match kind {
            0x00 => value = parse_binary_vdf(data, offset, end, keys)?,
            0x01 => value.value = read_cstring(data, offset, end)?,
            0x02 | 0x03 | 0x04 | 0x06 => {
                value.value = read_u32(data, *offset)?.to_string();
                *offset += 4;
            }
            0x05 => {
                let begin = *offset;
                while *offset + 1 < end && (data[*offset] != 0 || data[*offset + 1] != 0) {
                    *offset += 2;
                }
                if *offset + 1 >= end {
                    return Err(());
                }
                // Launch metadata is UTF-8. Preserve a readable ASCII subset for
                // the uncommon wide-string values without adding a codec dependency.
                value.value = data[begin..*offset]
                    .chunks(2)
                    .map(|c| {
                        if c[0] < 0x80 && c[1] == 0 {
                            c[0] as char
                        } else {
                            '?'
                        }
                    })
                    .collect();
                *offset += 2;
            }
            0x07 | 0x0a => {
                value.value = read_u64(data, *offset)?.to_string();
                *offset += 8;
            }
            _ => return Err(()),
        }
        result.children.push((key.clone(), value));
    }
    Err(())
}

fn normalized_os(launch: &Node) -> &'static str {
    let value = launch
        .find("config")
        .and_then(|config| config.find("oslist"))
        .map(|os| os.value.to_ascii_lowercase())
        .unwrap_or_default();
    // Windows installs do not contain Linux-only depots. Selecting their paths
    // can make even the Steam broker fail before launch (ERROR_DIRECTORY).
    if !cfg!(windows) && value.contains("linux") {
        "linux"
    } else if value.is_empty() || value.contains("windows") {
        "windows"
    } else {
        ""
    }
}

fn join_steam_path(base: &Path, relative: &str) -> PathBuf {
    base.join(relative.replace('\\', "/"))
}

fn apply_launch_node(game: &mut Game, appinfo: &Node, required_os: &str) {
    // Catalog discovery may enrich an installed record a second time. Do not
    // retain an earlier OS/tool when Steam's explicit selection has changed.
    game.launch_executable.clear();
    game.launch_working_dir.clear();
    game.launch_arguments.clear();
    game.launch_os.clear();
    game.proton_path.clear();
    game.proton_runtime_path.clear();
    game.steam_client_path.clear();
    game.compatdata_path.clear();
    let Some(launches) = appinfo.find("config").and_then(|c| c.find("launch")) else {
        return;
    };
    let mut selected: Option<&Node> = None;
    let mut selected_score = -1;
    for (index, launch) in &launches.children {
        let os = normalized_os(launch);
        if launch.find("executable").is_none_or(|e| e.value.is_empty())
            || os.is_empty()
            || (!required_os.is_empty() && os != required_os)
        {
            continue;
        }
        let mut score = if os == "linux" { 200 } else { 100 };
        if index == "0" {
            score += 20;
        }
        if launch
            .find("type")
            .is_some_and(|t| t.value == "default" || t.value == "none")
        {
            score += 10;
        }
        if score > selected_score {
            selected = Some(launch);
            selected_score = score;
        }
    }
    let Some(selected) = selected else {
        return;
    };
    game.launch_executable = join_steam_path(
        &game.install_dir,
        &selected.find("executable").unwrap().value,
    );
    game.launch_os = normalized_os(selected).into();
    if let Some(arguments) = selected.find("arguments") {
        game.launch_arguments = arguments.value.clone();
    }
    game.launch_working_dir = match selected.find("workingdir") {
        Some(working) if !working.value.is_empty() => {
            join_steam_path(&game.install_dir, &working.value)
        }
        _ => get_parent_path(&game.launch_executable),
    };
}

/// Like std::filesystem::path::parent_path, which keeps "." components
fn get_parent_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let separators: &[char] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    match text.rfind(separators) {
        Some(end) => {
            let parent = text[..end].trim_end_matches(separators);
            if parent.is_empty() {
                text[..1].into()
            } else {
                parent.into()
            }
        }
        None => PathBuf::new(),
    }
}

fn apply_common_node(game: &mut Game, appinfo: &Node) {
    let Some(common) = appinfo.find("common") else {
        return;
    };
    if let Some(name) = common.find("name").filter(|n| !n.value.is_empty()) {
        game.name = name.value.clone();
    }
    if let Some(kind) = common.find("type").filter(|t| !t.value.is_empty()) {
        game.app_type = kind.value.clone();
    }
}

struct CompatibilityTool {
    name: String,
    supported_config: bool,
}

fn get_explicit_compatibility_tools(
    steam_root: &Path,
    games: &BTreeMap<u32, Game>,
) -> BTreeMap<u32, CompatibilityTool> {
    let doc = read_vdf(&steam_root.join("config/config.vdf"));
    let mapping = [
        "InstallConfigStore",
        "Software",
        "Valve",
        "Steam",
        "CompatToolMapping",
    ]
    .iter()
    .try_fold(&doc, |node, key| node.find_ci(key));
    let mut result = BTreeMap::new();
    let Some(mapping) = mapping else {
        return result;
    };
    // Key 0 is a default for compatibility launches, not an instruction
    // to replace every available native Linux build with Windows.
    for id in games.keys() {
        let Some(entry) = mapping.find(&id.to_string()) else {
            continue;
        };
        if let Some(name) = entry.find_ci("name").filter(|n| !n.value.is_empty()) {
            let supported_config = entry.find_ci("config").is_none_or(|c| c.value.is_empty());
            result.insert(
                *id,
                CompatibilityTool {
                    name: name.value.clone(),
                    supported_config,
                },
            );
        }
    }
    result
}

fn is_proton_tool_declaration(tool: &Node) -> bool {
    tool.find_ci("from_oslist")
        .is_some_and(|n| n.value == "windows")
        && tool
            .find_ci("to_oslist")
            .is_some_and(|n| n.value == "linux")
}

fn is_supported_proton_directory(directory: &Path) -> bool {
    let doc = read_vdf(&directory.join("toolmanifest.vdf"));
    let command = doc
        .find_ci("manifest")
        .and_then(|m| m.find_ci("commandline"));
    // Other Windows-to-Linux compatibility tools have their own launch
    // protocols. A helper named 'proton' alone does not identify that protocol.
    command.is_some_and(|c| c.value == "/proton %verb%") && directory.join("proton").is_file()
}

fn resolve_explicit_proton(
    name: &str,
    steam_root: &Path,
    steam_play_manifest: &Node,
    games: &BTreeMap<u32, Game>,
) -> PathBuf {
    let mut declarations = Vec::new();
    if let Ok(entries) = fs::read_dir(steam_root.join("compatibilitytools.d")) {
        for entry in entries.map_while(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                declarations.push(path.join("compatibilitytool.vdf"));
            } else if path.extension().is_some_and(|e| e == "vdf") {
                declarations.push(path);
            }
        }
    }
    declarations.sort();
    let mut custom_proton = None;
    for path in declarations {
        let doc = read_vdf(&path);
        let Some(tool) = doc
            .find_ci("compatibilitytools")
            .and_then(|root| root.find_ci("compat_tools"))
            .and_then(|tools| tools.find(name))
        else {
            continue;
        };
        // Steam's precedence for duplicate custom declarations is not a stable
        // API. Decline an ambiguous direct launch instead of guessing a tool.
        if custom_proton.is_some() {
            return PathBuf::new();
        }
        let install = tool.find_ci("install_path").filter(|i| !i.value.is_empty());
        let (true, Some(install)) = (is_proton_tool_declaration(tool), install) else {
            return PathBuf::new();
        };
        let parent = path.parent().unwrap_or(Path::new(""));
        let directory = if install.value == "." {
            parent.into()
        } else {
            parent.join(&install.value)
        };
        if !is_supported_proton_directory(&directory) {
            return PathBuf::new();
        }
        custom_proton = Some(providers::lexically_normal(&directory));
    }
    if let Some(custom) = custom_proton {
        return custom;
    }

    // Official tools are named by the Steam Play manifest, rather than by
    // their install folder. Prefer an exact internal name over an alias.
    let Some(tools) = steam_play_manifest
        .find("extended")
        .and_then(|e| e.find("compat_tools"))
    else {
        return PathBuf::new();
    };
    let mut tool = tools.find(name);
    if tool.is_none() {
        for (_, candidate) in &tools.children {
            let aliases = candidate
                .find("aliases")
                .map(|a| a.value.as_str())
                .unwrap_or_default();
            // Like std::getline, which yields no empty last field
            let mut fields: Vec<&str> = aliases.split(',').collect();
            if fields.last() == Some(&"") {
                fields.pop();
            }
            for alias in fields {
                if alias == name {
                    if tool.is_some_and(|t| !std::ptr::eq(t, candidate)) {
                        return PathBuf::new();
                    }
                    tool = Some(candidate);
                }
            }
        }
    }
    let Some(tool) = tool.filter(|t| is_proton_tool_declaration(t)) else {
        return PathBuf::new();
    };
    let Some(id) = tool
        .number("appid")
        .filter(|id| (1..=u32::MAX as u64).contains(id))
    else {
        return PathBuf::new();
    };
    match games.get(&(id as u32)) {
        Some(installed)
            if installed.installed && is_supported_proton_directory(&installed.install_dir) =>
        {
            installed.install_dir.clone()
        }
        _ => PathBuf::new(),
    }
}

fn enrich_from_appinfo(path: &Path, games: &mut BTreeMap<u32, Game>) -> Result<(), ()> {
    let Ok(data) = fs::read(path) else {
        return Ok(());
    };
    if data.len() < 20 || read_u32(&data, 0)? != 0x07564429 {
        return Ok(());
    }
    let string_table_offset = read_u64(&data, 8)?;
    if string_table_offset > (data.len() - 4) as u64 {
        return Ok(());
    }
    let string_table_offset = string_table_offset as usize;
    let mut strings_offset = string_table_offset;
    let string_count = read_u32(&data, strings_offset)? as usize;
    strings_offset += 4;
    if string_count > data.len() - strings_offset {
        return Ok(());
    }
    let mut keys = Vec::with_capacity(string_count);
    for _ in 0..string_count {
        keys.push(read_cstring(&data, &mut strings_offset, data.len())?);
    }

    let steam_root = path
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new(""));
    let overrides = get_explicit_compatibility_tools(steam_root, games);
    let mut steam_play_manifest = Node::default();
    let mut launch_metadata = BTreeMap::new();
    let mut offset = 16;
    while offset + 4 <= string_table_offset {
        let app_id = read_u32(&data, offset)?;
        if app_id == 0 || offset + 68 > string_table_offset {
            break;
        }
        let entry_size = read_u32(&data, offset + 4)? as usize;
        if entry_size > string_table_offset - offset - 8 {
            break;
        }
        let entry_end = offset + 8 + entry_size;
        let value_offset = offset + 68;
        if entry_size < 60 || entry_end > string_table_offset || value_offset > entry_end {
            break;
        }
        if games.contains_key(&app_id) || (app_id == 891390 && !overrides.is_empty()) {
            let mut cursor = value_offset;
            // A single malformed/cache-version entry must not suppress the rest
            // of Steam discovery; unresolved games keep the broker fallback.
            if let Ok(mut root) = parse_binary_vdf(&data, &mut cursor, entry_end, &keys) {
                if let Some(index) = root.children.iter().position(|(k, _)| k == "appinfo") {
                    root = root.children.swap_remove(index).1;
                }
                if app_id == 891390 {
                    steam_play_manifest = root.clone();
                }
                if let Some(game) = games.get_mut(&app_id) {
                    apply_common_node(game, &root);
                    launch_metadata.entry(app_id).or_insert(root);
                }
            }
        }
        offset = entry_end;
    }
    let mut resolved_tools: HashMap<String, PathBuf> = HashMap::new();
    for (id, metadata) in launch_metadata {
        let Some(tool) = overrides.get(&id) else {
            apply_launch_node(games.get_mut(&id).unwrap(), &metadata, "");
            apply_proton_metadata(games.get_mut(&id).unwrap());
            continue;
        };
        let proton = if tool.supported_config {
            match resolved_tools.get(&tool.name) {
                Some(proton) => proton.clone(),
                None => {
                    let proton = resolve_explicit_proton(
                        &tool.name,
                        steam_root,
                        &steam_play_manifest,
                        games,
                    );
                    resolved_tools.insert(tool.name.clone(), proton.clone());
                    proton
                }
            }
        } else {
            PathBuf::new()
        };
        let game = games.get_mut(&id).unwrap();
        if proton.as_os_str().is_empty() {
            apply_launch_node(game, &Node::default(), "");
            continue;
        }
        apply_launch_node(game, &metadata, "windows");
        if game.launch_executable.as_os_str().is_empty() || !game.launch_executable.is_file() {
            game.launch_executable.clear();
            continue;
        }
        game.proton_path = proton;
        game.steam_client_path = steam_root.into();
        apply_proton_metadata(game);
    }
    Ok(())
}

fn apply_user_metadata(steam_root: &Path, games: &mut BTreeMap<u32, Game>, include_history: bool) {
    let Ok(users) = fs::read_dir(steam_root.join("userdata")) else {
        return;
    };
    for user in users.map_while(Result::ok) {
        if !user.path().is_dir() {
            continue;
        }
        let Some(text) = read_text(&user.path().join("config/localconfig.vdf")) else {
            continue;
        };
        let doc = parse_vdf(&text);
        let Some(apps) = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"]
            .iter()
            .try_fold(&doc, |node, key| node.find(key))
        else {
            continue;
        };
        for (id_text, app) in &apps.children {
            let Some(id) = parse_stoull(id_text).filter(|id| (1..=u32::MAX as u64).contains(id))
            else {
                continue;
            };
            let last_played = app.number("LastPlayed").unwrap_or(0);
            let playtime = app.number("Playtime").unwrap_or(0);
            let id = id as u32;
            let game = match games.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(_) if !include_history || (last_played == 0 && playtime == 0) => {
                    continue;
                }
                Entry::Vacant(entry) => entry.insert(Game {
                    stable_id: format!("steam:{id_text}"),
                    ..Game::new(id)
                }),
            };
            game.last_played = game.last_played.max(last_played);
            game.playtime_minutes = game.playtime_minutes.max(playtime);
            if let Some(options) = app.find("LaunchOptions").filter(|o| !o.value.is_empty()) {
                game.launch_options = options.value.clone();
            }
        }
    }
}

/// Reads lines like std::getline: None at the end of the file
fn get_lines(path: &Path) -> Vec<String> {
    let Ok(content) = fs::read(path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = content
        .split(|&c| c == b'\n')
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn apply_proton_metadata(game: &mut Game) {
    if game.launch_os != "windows" {
        return;
    }
    game.compatdata_path = game
        .library_path
        .join("steamapps")
        .join("compatdata")
        .join(game.app_id.to_string());
    let lines = get_lines(&game.compatdata_path.join("config_info"));
    if lines.len() < 2 {
        return;
    }
    let files_path = &lines[1];
    let steam_client_path = lines.get(3).cloned().unwrap_or_default();
    // An explicit current selection has already resolved the tool and client.
    // config_info is prefix history and may still refer to an older Proton.
    if game.proton_path.as_os_str().is_empty() {
        let Some(marker) = files_path.find("/files/") else {
            return;
        };
        game.proton_path = normalize_pressure_vessel_host_path(Path::new(&files_path[..marker]));
    }

    let normalized_client = normalize_pressure_vessel_host_path(Path::new(&steam_client_path));
    let steamapps = if !game.steam_client_path.as_os_str().is_empty()
        && game.steam_client_path.join("steamapps").is_dir()
    {
        game.steam_client_path.join("steamapps")
    } else if !steam_client_path.is_empty() && normalized_client.join("steamapps").is_dir() {
        game.steam_client_path = normalized_client;
        game.steam_client_path.join("steamapps")
    } else {
        let Some(steamapps) = game
            .proton_path
            .ancestors()
            .find(|p| p.file_name().is_some_and(|n| n == "steamapps"))
        else {
            return;
        };
        game.steam_client_path = steamapps.parent().unwrap_or(Path::new("")).into();
        steamapps.into()
    };

    let Some(text) = read_text(&game.proton_path.join("toolmanifest.vdf")) else {
        return;
    };
    let tool_doc = parse_vdf(&text);
    let Some(required) = tool_doc
        .find("manifest")
        .and_then(|m| m.find("require_tool_appid"))
    else {
        return;
    };
    let Some(required_id) =
        parse_stoull(&required.value).filter(|id| (1..=u32::MAX as u64).contains(id))
    else {
        return;
    };

    // Steam can install the pressure-vessel runtime beside the game even when
    // a compatibility tool records a different client root. Prefer that
    // authoritative game library, then the client library. This is the layout
    // used by current UMU-Proton installs and avoids silently falling back to
    // an already-running Steam process that cannot inherit the stream limit.
    let mut visited = HashSet::new();
    for runtime_steamapps in [game.library_path.join("steamapps"), steamapps] {
        let Some(canonical) = weakly_canonical(&runtime_steamapps) else {
            continue;
        };
        if !visited.insert(canonical) {
            continue;
        }
        let Some(text) =
            read_text(&runtime_steamapps.join(format!("appmanifest_{required_id}.acf")))
        else {
            continue;
        };
        let doc = parse_vdf(&text);
        let Some(state) = doc.find("AppState") else {
            continue;
        };
        let install_dir = state
            .find("installdir")
            .map(|d| d.value.as_str())
            .unwrap_or_default();
        if state.number("appid") != Some(required_id)
            || install_dir.is_empty()
            || install_dir == "."
            || install_dir == ".."
            || install_dir.len() > 255
            || install_dir.contains(['/', '\\'])
        {
            continue;
        }
        let runtime = runtime_steamapps.join("common").join(install_dir);
        if runtime.join("_v2-entry-point").is_file() {
            game.proton_runtime_path = runtime;
            break;
        }
    }
}

/// Normalizes Pressure Vessel container host paths (e.g. /run/host/usr -> /usr)
fn normalize_pressure_vessel_host_path(input: &Path) -> PathBuf {
    if cfg!(target_os = "linux") && !input.as_os_str().is_empty() {
        let value = generic(&providers::lexically_normal(input));
        if let Some(rest) = value.strip_prefix("/run/host/") {
            return Path::new("/").join(rest);
        }
        if value == "/run/host" {
            return "/".into();
        }
    }
    input.into()
}

pub fn get_default_library_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let env = |name| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(windows)]
    user_scope::with(|sid| {
        for root in user_scope::get_registry_roots(sid) {
            add_root(&mut roots, root);
        }
        for name in ["PROGRAMFILES(X86)", "PROGRAMFILES", "LOCALAPPDATA"] {
            if let Some(dir) = env(name) {
                add_root(&mut roots, dir.join("Steam"));
            }
        }
    });
    #[cfg(target_os = "macos")]
    if let Some(home) = env("HOME") {
        add_root(&mut roots, home.join("Library/Application Support/Steam"));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        // The CAP_SYS_ADMIN machine daemon must not parse desktop-user-controlled
        // provider data. A session-side scanner can populate the machine catalog;
        // until then, retain the already migrated catalog and expose no home roots.
        if providers::is_machine_host() {
            return roots;
        }
        if let Some(home) = env("HOME") {
            for relative in [
                ".local/share/Steam",
                ".steam/steam",
                ".steam/root",
                ".steam/debian-installation",
                // Flatpak Steam keeps its native library metadata in the sandbox data
                // directory. Libraries added on other mounts are then picked up from
                // its libraryfolders.vdf just like a native installation.
                ".var/app/com.valvesoftware.Steam/data/Steam",
                ".var/app/com.valvesoftware.Steam/.local/share/Steam",
                "snap/steam/common/.local/share/Steam",
            ] {
                add_root(&mut roots, home.join(relative));
            }
        }
        if let Some(xdg) = env("XDG_DATA_HOME") {
            add_root(&mut roots, xdg.join("Steam"));
        }
    }
    roots
}

#[cfg(target_os = "linux")]
fn get_machine_catalog() -> Option<std::sync::Arc<crate::provider_scan::SteamCatalog>> {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    static CACHE: Mutex<Option<(Instant, Option<Arc<crate::provider_scan::SteamCatalog>>)>> =
        Mutex::new(None);
    providers::get_cached(&CACHE, || {
        crate::provider_scan::scan_steam_session().map(Arc::new)
    })
}

pub fn is_available() -> bool {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog().is_some_and(|catalog| catalog.available);
    }
    !get_default_library_roots().is_empty()
}

fn get_steam_root(root: &Path) -> PathBuf {
    steamapps_for(root)
        .and_then(|apps| apps.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| root.into())
}

fn merge_duplicate(candidate: &mut Game, other: Game) {
    // A duplicate manifest can be reached through multiple roots. Keep
    // the first deterministic record but fill artwork/type gaps from
    // the later record.
    let fill = |target: &mut PathBuf, source: PathBuf| {
        if target.as_os_str().is_empty() {
            *target = source;
        }
    };
    fill(&mut candidate.portrait_path, other.portrait_path);
    fill(&mut candidate.boxart_path, other.boxart_path);
    fill(&mut candidate.artwork_path, other.artwork_path);
    fill(&mut candidate.header_path, other.header_path);
    fill(&mut candidate.icon_path, other.icon_path);
    if candidate.artwork_format.is_empty() {
        candidate.artwork_format = other.artwork_format;
    }
    if candidate.app_type.is_empty() {
        candidate.app_type = other.app_type;
    }
}

/// Installed games under the Steam roots, or the default ones. Duplicate app IDs are collapsed.
pub fn discover(requested_roots: &[PathBuf]) -> Vec<Game> {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog()
            .filter(|catalog| catalog.available)
            .map(|catalog| {
                catalog
                    .games
                    .iter()
                    .filter(|g| g.installed)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
    }
    #[cfg(windows)]
    return user_scope::with(|_| discover_roots(requested_roots))
        .into_values()
        .collect();
    #[cfg(not(windows))]
    discover_roots(requested_roots).into_values().collect()
}

fn discover_roots(requested_roots: &[PathBuf]) -> BTreeMap<u32, Game> {
    let roots = if requested_roots.is_empty() {
        get_default_library_roots()
    } else {
        requested_roots.to_vec()
    };
    let mut found: BTreeMap<u32, Game> = BTreeMap::new();
    let mut parsed_libraries = HashSet::new();
    let mut scan_library = |library: &Path| {
        let Some(apps) = steamapps_for(library) else {
            return;
        };
        if !parsed_libraries.insert(generic(
            &weakly_canonical(&apps).unwrap_or_else(|| apps.clone()),
        )) {
            return;
        }
        let Ok(entries) = fs::read_dir(&apps) else {
            return;
        };
        for entry in entries.map_while(Result::ok) {
            let path = entry.path();
            if !path.is_file()
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("appmanifest_")
                || path.extension().is_none_or(|e| e != "acf")
            {
                continue;
            }
            let Some(text) = read_text(&path) else {
                continue;
            };
            let doc = parse_vdf(&text);
            let app = doc.find("AppState").unwrap_or(&doc);
            let Some(id) = app
                .number("appid")
                .filter(|id| (1..=u32::MAX as u64).contains(id))
            else {
                continue;
            };
            let mut game = Game::new(id as u32);
            game.installed = true;
            let text = |key| app.find(key).map(|n| n.value.clone());
            game.name = text("name").unwrap_or_default();
            game.app_type = text("type").unwrap_or_default();
            if let Some(dir) = text("installdir") {
                game.install_dir = apps.join("common").join(dir);
            }
            game.library_path = apps.parent().unwrap_or(Path::new("")).into();
            if let Some(flags) = app.number("StateFlags") {
                game.state_flags = flags as u32;
            }
            if let Some(updated) = app.number("LastUpdated") {
                game.last_updated = updated;
            }
            // A manifest can linger while an uninstall/move is in progress. Do
            // not advertise or launch it unless Steam's declared install folder
            // currently exists. StateFlags alone is not reliable during updates.
            if game.install_dir.as_os_str().is_empty() || !game.install_dir.is_dir() {
                continue;
            }
            game.set_artwork(find_artwork(game.app_id, &game.library_path, &roots));
            match found.get_mut(&game.app_id) {
                Some(existing) => merge_duplicate(existing, game),
                None => {
                    found.insert(game.app_id, game);
                }
            }
        }
    };

    for root in &roots {
        let apps = steamapps_for(root);
        if let Some(apps) = &apps {
            scan_library(apps);
        }
        let file = match &apps {
            Some(apps) => apps.join("libraryfolders.vdf"),
            None => root.join("steamapps/libraryfolders.vdf"),
        };
        let Some(text) = read_text(&file) else {
            continue;
        };
        let doc = parse_vdf(&text);
        let libraries = doc.find("libraryfolders").unwrap_or(&doc);
        for (_, node) in &libraries.children {
            // Legacy libraryfolders.vdf may use a direct path value.
            let path = node
                .find("path")
                .or((!node.value.is_empty()).then_some(node));
            if let Some(path) = path {
                scan_library(Path::new(&path.value));
            }
        }
    }
    if !cfg!(windows) {
        let mut metadata_roots = HashSet::new();
        for root in &roots {
            let steam_root = get_steam_root(root);
            if weakly_canonical(&steam_root).is_some_and(|key| metadata_roots.insert(key)) {
                // Local launch metadata is an optimization. Steam's broker remains
                // the safe fallback for an unreadable or newly-versioned cache.
                if enrich_from_appinfo(&steam_root.join("appcache/appinfo.vdf"), &mut found).is_ok()
                {
                    apply_user_metadata(&steam_root, &mut found, false);
                }
            }
        }
    }
    found
}

/// Installed games plus the ones in Steam's local play history, without any Web API
pub fn discover_catalog(requested_roots: &[PathBuf]) -> Vec<Game> {
    #[cfg(target_os = "linux")]
    if providers::is_machine_host() {
        return get_machine_catalog()
            .filter(|catalog| catalog.available)
            .map(|catalog| catalog.games.clone())
            .unwrap_or_default();
    }
    #[cfg(windows)]
    return user_scope::with(|_| discover_catalog_roots(requested_roots));
    #[cfg(not(windows))]
    discover_catalog_roots(requested_roots)
}

fn discover_catalog_roots(requested_roots: &[PathBuf]) -> Vec<Game> {
    let roots = if requested_roots.is_empty() {
        get_default_library_roots()
    } else {
        requested_roots.to_vec()
    };
    let mut found = discover_roots(&roots);
    let mut metadata_roots = HashSet::new();
    for root in &roots {
        let steam_root = get_steam_root(root);
        if !weakly_canonical(&steam_root).is_some_and(|key| metadata_roots.insert(key)) {
            continue;
        }
        // Preserve installed discovery if Steam is rewriting either cache.
        apply_user_metadata(&steam_root, &mut found, true);
        let _ = enrich_from_appinfo(&steam_root.join("appcache/appinfo.vdf"), &mut found);
    }
    found
        .into_values()
        .filter(|game| !game.name.is_empty())
        .map(|mut game| {
            if !game.installed {
                game.set_artwork(find_artwork(game.app_id, Path::new(""), &roots));
            }
            game
        })
        .collect()
}

pub fn get_launch_uri(app_id: u32) -> String {
    if app_id == 0 {
        String::new()
    } else {
        format!("steam://rungameid/{app_id}")
    }
}

pub fn get_launch_command(app_id: u32) -> String {
    if app_id == 0 {
        return String::new();
    }
    if cfg!(windows) {
        return format!("cmd /c start \"\" {}", get_launch_uri(app_id));
    }
    if cfg!(target_os = "macos") {
        return format!("open {}", get_launch_uri(app_id));
    }
    // The machine host has no desktop of its own; the session broker runs
    // `steam -applaunch` inside the selected desktop session for it.
    if providers::is_machine_host() {
        return format!("{SESSION_EXEC} steam {app_id}");
    }
    // Send the request directly to Steam. Desktop URI openers can exit
    // successfully even when KDE drops the handoff during an output switch.
    format!("steam -applaunch {app_id}")
}

pub const SESSION_EXEC: &str = "/usr/libexec/vibeshine/vibeshine-session-exec";

#[cfg(target_os = "linux")]
#[derive(serde::Deserialize, Clone)]
pub struct SessionLaunchPolicy {
    pub provider: String,
    pub limit_millihz: u32,
    pub preset: String,
    pub always_show_graph: bool,
    pub limiter_method: String,
    pub smooth_motion: bool,
    pub smooth_motion_graphics_queue: bool,
    pub hdr: bool,
    pub wayland_hdr_compatibility: bool,
    pub proton_dualsense_compatibility: bool,
    pub playstation_controller_attached: bool,
}

#[cfg(target_os = "linux")]
fn is_valid_session_launch_policy(p: &SessionLaunchPolicy) -> bool {
    let overlay = p.provider == "mangohud" || p.provider == "mangohud-proton";
    let limited = overlay || p.provider == "proton";
    if (p.playstation_controller_attached && !p.proton_dualsense_compatibility)
        || (!limited && p.provider != "disabled")
        || (limited && !(1000..=1000000).contains(&p.limit_millihz))
        || (!limited && p.limit_millihz != 0)
        || !matches!(p.preset.as_str(), "custom" | "1" | "2" | "3" | "4")
        || (!overlay && (p.preset != "custom" || p.always_show_graph))
        || (p.limiter_method != "early" && p.limiter_method != "late")
        || (p.provider != "mangohud" && p.limiter_method != "late")
        || (!p.smooth_motion && p.smooth_motion_graphics_queue)
        || (p.wayland_hdr_compatibility && !p.hdr)
    {
        return false;
    }
    limited || p.smooth_motion || p.hdr || p.proton_dualsense_compatibility
}

/// The one canonical machine-host command that delegates Steam metadata parsing and the
/// direct launch to the selected desktop UID, empty for an invalid policy
#[cfg(target_os = "linux")]
pub fn get_session_launch_command(app_id: u32, p: &SessionLaunchPolicy) -> String {
    if app_id == 0 || !is_valid_session_launch_policy(p) {
        return String::new();
    }
    let flag = |value: bool| if value { "1" } else { "0" };
    format!(
        "{SESSION_EXEC} steam-direct {app_id} {} {} {} {} {} {} {} {} {} {} {}",
        p.provider,
        p.limit_millihz,
        p.preset,
        flag(p.always_show_graph),
        p.limiter_method,
        flag(p.smooth_motion),
        flag(p.smooth_motion_graphics_queue),
        flag(p.hdr),
        flag(p.wayland_hdr_compatibility),
        flag(p.proton_dualsense_compatibility),
        flag(p.playstation_controller_attached),
    )
}

/// The session broker's arguments for a canonical session launch command
#[cfg(target_os = "linux")]
pub fn get_session_launch_arguments(command: &str) -> Option<Vec<String>> {
    let tokens: Vec<&str> = command.split(' ').collect();
    if tokens.iter().any(|t| t.is_empty())
        || tokens.len() != 14
        || tokens[0] != SESSION_EXEC
        || tokens[1] != "steam-direct"
    {
        return None;
    }
    let flag = |index: usize| match tokens[index] {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    };
    let app_id = parse_u32(tokens[2]).filter(|id| *id != 0)?;
    let policy = SessionLaunchPolicy {
        provider: tokens[3].into(),
        limit_millihz: parse_u32(tokens[4])?,
        preset: tokens[5].into(),
        always_show_graph: flag(6)?,
        limiter_method: tokens[7].into(),
        smooth_motion: flag(8)?,
        smooth_motion_graphics_queue: flag(9)?,
        hdr: flag(10)?,
        wayland_hdr_compatibility: flag(11)?,
        proton_dualsense_compatibility: flag(12)?,
        playstation_controller_attached: flag(13)?,
    };
    (get_session_launch_command(app_id, &policy) == command)
        .then(|| tokens[1..].iter().map(|t| t.to_string()).collect())
}

#[cfg(target_os = "linux")]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A direct Linux launch that keeps Steam's user launch options with Vibeshine's game process
/// wrapper at %command%. Falls back to the Steam broker when local metadata is incomplete.
pub fn get_game_launch_command(game: &Game) -> String {
    #[cfg(not(target_os = "linux"))]
    return get_launch_command(game.app_id);
    #[cfg(target_os = "linux")]
    {
        if game.app_id == 0 || game.launch_executable.as_os_str().is_empty() {
            return get_launch_command(game.app_id);
        }
        let mut wrapper = "/usr/bin/vibeshine-mangohud".to_owned();
        // Relocatable installations ship the helper beside the running host.
        // Resolve the executable itself so switching a bundle's "current"
        // symlink cannot send an older host through a different release's helper.
        if let Ok(executable) = fs::read_link("/proc/self/exe") {
            let bundled = executable
                .parent()
                .unwrap_or(Path::new(""))
                .join("vibeshine-mangohud");
            if bundled != Path::new(&wrapper)
                && bundled.is_file()
                && providers::is_executable(&bundled)
            {
                wrapper = shell_quote(&generic(&bundled));
            }
        }
        let id = game.app_id;
        let mut command =
            format!("{wrapper} --appid {id} -- env SteamAppId={id} SteamGameId={id} ");
        if game.launch_os == "windows" {
            if [
                &game.compatdata_path,
                &game.proton_path,
                &game.proton_runtime_path,
                &game.steam_client_path,
            ]
            .iter()
            .any(|p| p.as_os_str().is_empty())
            {
                return get_launch_command(id);
            }
            let steamapps = game.library_path.join("steamapps");
            let client_steamapps = game.steam_client_path.join("steamapps");
            let shader_cache = steamapps.join("shadercache").join(id.to_string());
            let mut library_paths = generic(&steamapps);
            if client_steamapps != steamapps {
                library_paths += &format!(":{}", generic(&client_steamapps));
            }
            let tool_paths = format!(
                "{}:{}",
                generic(&game.proton_path),
                generic(&game.proton_runtime_path)
            );
            let q = |path: &Path| shell_quote(&generic(path));
            command += &format!("STEAM_COMPAT_APP_ID={id} SteamOverlayGameId={id} ");
            command += &format!("STEAM_COMPAT_DATA_PATH={} ", q(&game.compatdata_path));
            command += &format!(
                "STEAM_COMPAT_CLIENT_INSTALL_PATH={} ",
                q(&game.steam_client_path)
            );
            command += &format!("STEAM_COMPAT_INSTALL_PATH={} ", q(&game.install_dir));
            command += &format!(
                "STEAM_COMPAT_LIBRARY_PATHS={} ",
                shell_quote(&library_paths)
            );
            command += &format!("STEAM_COMPAT_TOOL_PATHS={} ", shell_quote(&tool_paths));
            command += &format!("STEAM_COMPAT_MOUNTS={} ", shell_quote(&tool_paths));
            command += &format!("STEAM_COMPAT_SHADER_PATH={} ", q(&shader_cache));
            command += &format!(
                "STEAM_COMPAT_MEDIA_PATH={} ",
                q(&shader_cache.join("fozmediav1"))
            );
            command += &format!("STEAM_COMPAT_TRANSCODED_MEDIA_PATH={} ", q(&shader_cache));
            command += &format!(
                "DXVK_STATE_CACHE_PATH={} ",
                q(&shader_cache.join("DXVK_state_cache"))
            );
            command += &format!(
                "__GL_SHADER_DISK_CACHE_PATH={} ",
                q(&shader_cache.join("nvidiav1"))
            );
            command += "__GL_SHADER_DISK_CACHE_APP_NAME=steamapp_shader_cache ";
            command += &format!(
                "__GL_SHADER_DISK_CACHE_READ_ONLY_APP_NAME={} ",
                shell_quote("steam_shader_cache;steamapp_merged_shader_cache")
            );
            command += "__GL_SHADER_DISK_CACHE_SKIP_CLEANUP=1 ";
            command += &q(&game.proton_runtime_path.join("_v2-entry-point"));
            command += " --verb=waitforexitandrun -- ";
            command += &q(&game.proton_path.join("proton"));
            command += &format!(" waitforexitandrun {}", q(&game.launch_executable));
        } else {
            command += &shell_quote(&generic(&game.launch_executable));
        }
        if !game.launch_arguments.is_empty() {
            command += &format!(" {}", game.launch_arguments);
        }
        let mut shell_command = if game.launch_options.is_empty() {
            command
        } else if game.launch_options.contains("%command%") {
            game.launch_options.replacen("%command%", &command, 1)
        } else {
            format!("{command} {}", game.launch_options)
        };
        // The desktop-session launcher inherits the broker's cwd, not Steam's
        // per-game working directory. Enter it before evaluating launch options
        // as well as the game, and never launch from an unrelated cwd on failure.
        if !game.launch_working_dir.as_os_str().is_empty() {
            shell_command = format!(
                "cd -- {} || exit $?; {shell_command}",
                shell_quote(&generic(&game.launch_working_dir))
            );
        }
        // Steam Launch Options are shell expressions, not argv fragments. They
        // commonly begin with environment assignments and may contain wrapper
        // commands or operators, so preserve those semantics explicitly.
        format!("/bin/sh -c {}", shell_quote(&shell_command))
    }
}

/// The installed games as JSON with their launch commands, for the session helpers
#[cfg(target_os = "linux")]
pub fn describe_games(games: &[Game]) -> Value {
    games
        .iter()
        .map(|game| {
            json!({
                "app_id": game.app_id,
                "installed": game.installed,
                "name": game.name,
                "install_dir": generic(&game.install_dir),
                "library_path": generic(&game.library_path),
                "proton_path": generic(&game.proton_path),
                "launch_os": game.launch_os,
                "working_dir": generic(&game.launch_working_dir),
                "command": get_game_launch_command(game),
                "broker_command": get_launch_command(game.app_id),
            })
        })
        .collect()
}

fn launch(app_id: u32) -> bool {
    let uri = get_launch_uri(app_id);
    if uri.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        use windows::core::{HSTRING, PCWSTR, w};
        let result = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(uri),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        result.0 as isize > 32
    }
    #[cfg(target_os = "macos")]
    return providers::spawn_detached("open", &[&uri], false);
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let id = app_id.to_string();
        if std::env::var_os("VIBESHINE_MACHINE_HOST").is_some() {
            providers::spawn_detached(SESSION_EXEC, &["steam", &id], false)
        } else {
            providers::spawn_detached("steam", &["-applaunch", &id], false)
        }
    }
}

pub fn get_canonical_uuid(app_id: u32) -> String {
    // UUID-shaped, deterministic namespace for Steam app IDs. The first
    // fields encode "STEAM" while the final 48 bits carry the app ID.
    format!("53544541-4d00-5000-8000-{app_id:012x}")
}

pub fn is_importable(game: &Game, include_tools: bool) -> bool {
    if include_tools {
        return true;
    }
    // Steam's manifest type is authoritative when present; these are not
    // games (redistributables, runtimes, configuration and DLC). Keep a small
    // ID allowlist for old manifests that omit `type`.
    let kind = game.app_type.to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "tool" | "config" | "dlc" | "driver" | "music" | "video"
    ) {
        return false;
    }
    // Steamworks Common Redistributables, Steam Linux Runtime, Soldier/Proton/runtime generations
    if [228980, 1070560, 1391110, 1628350, 1824220, 1493710, 4183110].contains(&game.app_id) {
        return false;
    }
    // Older compatibility manifests commonly omit `type`. These narrow
    // provider-owned prefixes are a fallback, and steam_include_tools lets a
    // user explicitly override the classification.
    let name = game.name.to_ascii_lowercase();
    !name.starts_with("proton ")
        && !name.starts_with("steam linux runtime")
        && name != "steamworks common redistributables"
}

fn filter_games(games: &[Game], exclusions: &[Exclusion], include_tools: bool) -> Vec<Game> {
    games
        .iter()
        .filter(|game| {
            is_importable(game, include_tools)
                && !providers::is_excluded(&game.app_id.to_string(), &game.name, exclusions)
        })
        .cloned()
        .collect()
}

fn select_games(games: &[Game], settings: &Settings) -> Vec<Game> {
    let mut selected = filter_games(games, &settings.exclude_games_meta, settings.include_tools);
    let all = settings.sync_all_installed;
    selected.retain(|game| game.installed && (all || game.last_played != 0));
    if all {
        return selected;
    }
    if settings.recent_games <= 0 {
        return Vec::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if settings.recent_max_age_days > 0 {
        let max_age = settings.recent_max_age_days as u64 * 24 * 60 * 60;
        selected.retain(|game| game.last_played <= now && now - game.last_played <= max_age);
    }
    selected.sort_by(|a, b| {
        b.last_played
            .cmp(&a.last_played)
            .then(a.app_id.cmp(&b.app_id))
    });
    selected.truncate(settings.recent_games as usize);
    selected
}

fn get_app_id(app: &Value) -> Option<u32> {
    let parse = |text: &str, radix| {
        u32::from_str_radix(text, radix)
            .ok()
            .filter(|_| !text.starts_with('+'))
    };
    match app.get("steam-id") {
        Some(Value::Number(id)) => {
            if let Some(id) = id.as_u64().filter(|id| *id <= u32::MAX as u64) {
                return Some(id as u32);
            }
        }
        Some(Value::String(raw)) => {
            if let Some(id) = parse(raw, 10) {
                return Some(id);
            }
            if raw.to_ascii_lowercase().starts_with("steam-") {
                return parse(&raw[6..], 10);
            }
        }
        _ => {}
    }
    let uuid = app.get("uuid")?.as_str()?.to_ascii_lowercase();
    if let Some(rest) = uuid.strip_prefix("steam-") {
        return parse(rest, 10);
    }
    uuid.strip_prefix("53544541-4d00-5000-8000-")
        .filter(|rest| rest.len() == 12)
        .and_then(|rest| parse(rest, 16))
}

fn get_id(app: &Value) -> String {
    match get_app_id(app) {
        Some(id) => id.to_string(),
        None => app
            .get("steam-id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .into(),
    }
}

fn update(app: &mut Value, game: &Game, source: &str) {
    let path = |path: &Path| generic(path);
    app["name"] = if game.name.is_empty() {
        format!("Steam {}", game.app_id)
    } else {
        game.name.clone()
    }
    .into();
    app["uuid"] = get_canonical_uuid(game.app_id).into();
    app["steam-id"] = game.app_id.to_string().into();
    app["steam-managed"] = "auto".into();
    app["steam-source"] = source.into();
    providers::set_or_erase(app, "steam-app-type", &game.app_type);
    app["cmd"] = get_game_launch_command(game).into();
    app["auto-detach"] = true.into();
    app["wait-all"] = false.into();
    providers::set_or_erase(app, "steam-install-dir", &path(&game.install_dir));
    providers::set_or_erase(app, "steam-library-path", &path(&game.library_path));
    providers::set_or_erase(app, "working-dir", &path(&game.launch_working_dir));
    providers::set_or_erase(app, "steam-icon-path", &path(&game.icon_path));
    providers::set_or_erase(app, "steam-header-path", &path(&game.header_path));
    let boxart = if game.boxart_path.as_os_str().is_empty() {
        &game.portrait_path
    } else {
        &game.boxart_path
    };
    providers::set_or_erase(app, "steam-boxart-path", &path(boxart));
    let object = app.as_object_mut().unwrap();
    if game.artwork_path.as_os_str().is_empty() {
        object.remove("steam-artwork-path");
        object.remove("steam-artwork-format");
    } else {
        object.insert("steam-artwork-path".into(), path(&game.artwork_path).into());
        providers::set_or_erase(app, "steam-artwork-format", &game.artwork_format);
    }
    let object = app.as_object_mut().unwrap();
    if !game.artwork_client_path.as_os_str().is_empty() {
        let client = path(&game.artwork_client_path);
        object.insert("steam-artwork-client-path".into(), client.clone().into());
        object.insert("steam-artwork-client-compatible".into(), true.into());
        object.insert("image-path".into(), client.into());
        return;
    }
    // Conversion failures and disappearing Steam cache files must not
    // leave stale compatibility metadata. If the prior image was our
    // managed cache, return to the built-in fallback; otherwise preserve
    // a user-selected custom image path.
    let previous = object.remove("steam-artwork-client-path");
    object.remove("steam-artwork-client-compatible");
    let previous = previous
        .as_ref()
        .and_then(Value::as_str)
        .unwrap_or_default();
    let image = object.get("image-path").and_then(Value::as_str);
    if (!previous.is_empty() && image == Some(previous)) || image.is_none_or(str::is_empty) {
        object.insert("image-path".into(), "./assets/steam.png".into());
    }
}

/// Reconciles the entries marked steam-managed, leaving manual entries and other providers'.
/// Returns whether the tree changed.
fn reconcile(
    entries: &mut Vec<Value>,
    input_games: &[Game],
    remove_uninstalled: bool,
    settings: &Settings,
    source: &str,
) -> bool {
    let exclusions = &settings.exclude_games_meta;
    let games = filter_games(input_games, exclusions, settings.include_tools);
    let by_id: HashMap<String, &Game> = games.iter().map(|g| (g.app_id.to_string(), g)).collect();
    let mut changed = false;
    let mut seen = HashSet::new();
    let mut index = 0;
    while index < entries.len() {
        let app = &mut entries[index];
        // Explicit Monitor profiles retain their identity and configuration,
        // even when provider metadata or a legacy provider UUID is present.
        if crate::apps::is_monitor_profile(app) {
            index += 1;
            continue;
        }
        let steam_id = get_id(app);
        let parsed_id = get_app_id(app);
        let managed = app.get("steam-managed").is_some_and(|m| m == "auto");
        // Early auto-imported entries already received Vibeshine's reserved,
        // deterministic Steam UUID but predate the steam-managed marker.  That
        // UUID is an ownership marker strong enough to adopt the entry.  Keep
        // shortcuts identified only by steam-id untouched as manual entries.
        let legacy_managed = app.get("steam-managed").is_none()
            && parsed_id.is_some_and(|id| {
                app.get("uuid")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.to_ascii_lowercase() == get_canonical_uuid(id))
            });
        if steam_id.is_empty() || (!managed && !legacy_managed) {
            // A manually added game may have been saved while artwork was offline.
            // Repair only provider-owned covers; leave its launch settings intact.
            if let Some(game) = by_id
                .get(&steam_id)
                .filter(|g| !g.artwork_client_path.as_os_str().is_empty())
            {
                let image = providers::get_text(app, "image-path");
                let previous = providers::get_text(app, "steam-artwork-client-path");
                if image.is_empty()
                    || image == "./assets/steam.png"
                    || (!previous.is_empty() && image == previous)
                {
                    let before = app.clone();
                    let path = generic(&game.artwork_client_path);
                    app["image-path"] = path.clone().into();
                    app["steam-artwork-client-path"] = path.into();
                    app["steam-artwork-client-compatible"] = true.into();
                    changed |= *app != before;
                }
            }
            index += 1;
            continue;
        }
        let name = providers::get_text(app, "name");
        // Exclusions are an explicit catalog policy and remove stale
        // auto-managed entries even when uninstall removal is disabled.
        if providers::is_excluded(&steam_id, &name, exclusions) || seen.contains(&steam_id) {
            entries.remove(index);
            changed = true;
            continue;
        }
        seen.insert(steam_id.clone());
        if let Some(game) = by_id.get(&steam_id) {
            let before = app.clone();
            update(app, game, source);
            changed |= *app != before;
        } else {
            if let Some(stale_id) = parsed_id {
                let before = app.clone();
                app["uuid"] = get_canonical_uuid(stale_id).into();
                app["steam-id"] = stale_id.to_string().into();
                app["steam-managed"] = "auto".into();
                changed |= *app != before;
            }
            if remove_uninstalled {
                entries.remove(index);
                changed = true;
                continue;
            }
        }
        index += 1;
    }
    for game in &games {
        let key = game.app_id.to_string();
        // Do not duplicate a manually managed entry that has the same provider ID.
        if seen.contains(&key) || entries.iter().any(|app| get_id(app) == key) {
            continue;
        }
        let mut app = json!({});
        update(&mut app, game, source);
        entries.push(app);
        changed = true;
    }
    changed
}

#[derive(serde::Deserialize, Default, Clone)]
pub struct Settings {
    enabled: bool,
    auto_sync: bool,
    sync_all_installed: bool,
    recent_games: i64,
    recent_max_age_days: i64,
    autosync_remove_uninstalled: bool,
    include_tools: bool,
    exclude_games_meta: Vec<Exclusion>,
}

fn get_settings() -> Settings {
    serde_json::from_value(crate::config::get_settings("steam")).unwrap_or_default()
}

/// Selects the games to sync, prepares their covers and reconciles them with apps.json.
/// Returns the selected games and whether the apps changed, or None for an empty apps.json
/// when `skip_empty`.
fn sync(
    catalog: &[Game],
    settings: &Settings,
    skip_empty: bool,
) -> Result<Option<(Vec<Game>, bool)>, String> {
    let mut games = select_games(catalog, settings);
    artwork::prepare_steam(&mut games, &crate::config::get_appdata());
    let remove = !settings.sync_all_installed || settings.autosync_remove_uninstalled;
    let source = if settings.sync_all_installed {
        "installed"
    } else {
        "recent"
    };
    let changed = providers::update_apps(skip_empty, |root| {
        reconcile(root, &games, remove, settings, source)
    })?;
    Ok(changed.map(|changed| (games, changed)))
}

pub static AUTO_SYNC: AutoSync = AutoSync::new();

fn sync_automatically(tracker: &mut Tracker) -> Result<(), String> {
    let settings = get_settings();
    if !settings.enabled || !settings.auto_sync || !is_available() {
        return Ok(());
    }
    let catalog = discover_catalog(&[]);
    let fingerprint = get_fingerprint(&catalog);
    if tracker.is_due(fingerprint) && sync(&catalog, &settings, true)?.is_some() {
        tracker.finish(fingerprint);
    }
    Ok(())
}

pub fn start_auto_sync() {
    AUTO_SYNC.start("Steam", sync_automatically);
}

/// Reconciles once the settings are applied. Steam is optional and may not have started yet,
/// so failures are ignored.
pub fn apply() {
    AUTO_SYNC.configure();
    let settings = get_settings();
    if settings.enabled && settings.auto_sync && is_available() {
        let _ = sync(&discover_catalog(&[]), &settings, true);
    }
}

/// A stable fingerprint of the discoverable catalog and its artwork sources, independent of
/// apps.json so a failed write is retried
fn get_fingerprint(games: &[Game]) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    for game in games {
        (
            game.app_id,
            &game.stable_id,
            &game.name,
            &game.session_artwork_revision,
            &game.artwork_format,
        )
            .hash(&mut hasher);
        (
            game.state_flags,
            game.last_updated,
            game.installed,
            game.last_played,
            game.playtime_minutes,
            &game.app_type,
        )
            .hash(&mut hasher);
        for path in [
            &game.install_dir,
            &game.library_path,
            &game.icon_path,
            &game.header_path,
            &game.portrait_path,
            &game.boxart_path,
            &game.artwork_path,
        ] {
            providers::hash_path(&mut hasher, path);
        }
    }
    hasher.finish()
}

fn describe_game(game: &Game, settings: &Settings) -> Value {
    let path = |path: &Path| generic(path);
    let id = game.app_id.to_string();
    json!({
        "appid": game.app_id,
        "steam_id": id,
        "stable_id": game.stable_id,
        "name": game.name,
        "install_dir": path(&game.install_dir),
        "library_path": path(&game.library_path),
        "icon_path": path(&game.icon_path),
        "header_path": path(&game.header_path),
        "portrait_path": path(&game.portrait_path),
        "boxart_path": path(&game.boxart_path),
        "artwork_path": path(&game.artwork_path),
        "artwork_client_path": path(&game.artwork_client_path),
        "artwork_format": game.artwork_format,
        "artwork_client_compatible": !game.artwork_client_path.as_os_str().is_empty(),
        "app_type": game.app_type,
        "installed": game.installed,
        "last_played": game.last_played,
        "playtime_minutes": game.playtime_minutes,
        "importable": is_importable(game, settings.include_tools),
        "launch_uri": get_launch_uri(game.app_id),
        "excluded": settings.exclude_games_meta.iter().any(|e| (!e.id.is_empty() && e.id == id) || (e.id.is_empty() && !e.name.is_empty() && e.name == game.name)),
        "filtered": !is_importable(game, settings.include_tools),
    })
}

pub fn get_status(_: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    let available = is_available();
    let found = discover(&[]);
    let include_tools = settings.include_tools;
    let exclusions = &settings.exclude_games_meta;
    let all_importable = filter_games(&found, &[], include_tools).len();
    let selected = select_games(&found, &settings);
    Ok(json!({
        "status": true,
        "provider": "steam",
        "enabled": settings.enabled,
        "forced": cfg!(target_os = "linux"),
        "available": available,
        "game_count": found.len(),
        "importable_game_count": filter_games(&selected, exclusions, include_tools).len(),
        "tool_game_count": found.len() - all_importable,
        "excluded_game_count": all_importable - filter_games(&found, exclusions, include_tools).len(),
        "selected_game_count": filter_games(&selected, &[], include_tools).len(),
        "exclude_games": exclusions,
        "auto_sync": settings.auto_sync,
        "sync_all_installed": settings.sync_all_installed,
        "recent_games": settings.recent_games,
        "recent_max_age_days": settings.recent_max_age_days,
        "autosync_remove_uninstalled": settings.autosync_remove_uninstalled,
        "include_tools": include_tools,
    }))
}

pub fn list_games(input: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    let mut games = discover_catalog(&[]);
    // Prepare only the selected game's cover. Browsing a large library
    // must not download or convert artwork for every search result.
    let query: Value = serde_json::from_slice(input).map_err(|e| e.to_string())?;
    if let Some(selected) = query.get("appid") {
        let selected = selected.as_str().ok_or("type must be string")?;
        games.retain(|game| game.app_id.to_string() == selected);
        artwork::prepare_steam(&mut games, &crate::config::get_appdata());
    }
    let games: Vec<Value> = games
        .iter()
        .map(|game| describe_game(game, &settings))
        .collect();
    Ok(json!({"status": true, "enabled": settings.enabled, "games": games}))
}

pub fn force_sync(_: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    if !settings.enabled {
        return Err("Steam integration is disabled".into());
    }
    if !is_available() {
        return Err("Steam installation was not found".into());
    }
    let (found, changed) = sync(&discover_catalog(&[]), &settings, false)?.unwrap();
    Ok(json!({
        "status": true,
        "changed": changed,
        "game_count": found.len(),
        "importable_game_count": filter_games(&found, &settings.exclude_games_meta, settings.include_tools).len(),
    }))
}

pub fn launch_game(body: &[u8]) -> Result<Value, String> {
    let settings = get_settings();
    if !settings.enabled {
        return Err("Steam integration is disabled".into());
    }
    let input: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
    let id = input
        .get("appid")
        .or_else(|| input.get("steam_id"))
        .unwrap_or(&Value::Null);
    let app_id = match id {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().map(|v| v as u64))
            .unwrap_or(0),
        Value::String(text) => {
            if text.is_empty() || !text.bytes().all(|c| c.is_ascii_digit()) {
                return Err("Steam app ID must be numeric".into());
            }
            text.parse().map_err(|_| "stoull")?
        }
        _ => 0,
    };
    if app_id == 0 || app_id > u32::MAX as u64 {
        return Err("Invalid Steam app ID or Steam launch failed".into());
    }
    let app_id = app_id as u32;
    let launchable = filter_games(
        &discover(&[]),
        &settings.exclude_games_meta,
        settings.include_tools,
    );
    if !launchable.iter().any(|game| game.app_id == app_id) || !launch(app_id) {
        return Err("Steam app ID is not installed, is excluded, or Steam launch failed".into());
    }
    Ok(json!({"status": true, "launch_uri": get_launch_uri(app_id)}))
}

/// Reads Steam's registration as the interactive user, keeping user-controlled paths and
/// library metadata under that user's access checks. Only the calling thread is impersonated.
#[cfg(windows)]
pub mod user_scope {
    use std::cell::RefCell;
    use std::os::windows::io::OwnedHandle;
    use std::path::PathBuf;

    use windows::Win32::Foundation::{ERROR_NO_TOKEN, GetLastError, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, RevertToSelf,
        TOKEN_IMPERSONATE, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, HKEY_USERS, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY,
        RRF_SUBKEY_WOW6464KEY, RegGetValueW,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTS_SESSION_INFOW, WTSActive, WTSEnumerateSessionsW, WTSFreeMemory,
        WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSQueryUserToken, WTSUserName,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetCurrentThread, OpenProcessToken,
        OpenThreadToken, SetThreadToken,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR, w};

    use crate::win;

    thread_local! {
        static ACTIVE: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
    }

    /// The user's SID string and whether it's SYSTEM
    pub fn get_token_user(token: HANDLE) -> Option<(String, bool)> {
        let mut bytes = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut bytes) };
        if (bytes as usize) < size_of::<TOKEN_USER>() || bytes > 65536 {
            return None;
        }
        let mut data = vec![0u64; (bytes as usize).div_ceil(8)];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(data.as_mut_ptr().cast()),
                bytes,
                &mut bytes,
            )
        }
        .ok()?;
        let sid = unsafe { (*data.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut text = PWSTR::null();
        unsafe { ConvertSidToStringSidW(sid, &mut text) }.ok()?;
        let result = unsafe { text.to_string() }.ok();
        unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
        Some((
            result?,
            unsafe { IsWellKnownSid(sid, WinLocalSystemSid) }.as_bool(),
        ))
    }

    fn get_interactive_session() -> Option<u32> {
        let mut sessions: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count = 0;
        unsafe { WTSEnumerateSessionsW(None, 0, 1, &mut sessions, &mut count) }.ok()?;
        let mut eligible = Vec::new();
        for session in unsafe { std::slice::from_raw_parts(sessions, count as usize) } {
            if session.SessionId == 0 || session.State != WTSActive {
                continue;
            }
            let mut name = PWSTR::null();
            let mut bytes = 0;
            let queried = unsafe {
                WTSQuerySessionInformationW(
                    None,
                    session.SessionId,
                    WTSUserName,
                    &mut name,
                    &mut bytes,
                )
            }
            .is_ok();
            if queried
                && !name.is_null()
                && bytes as usize > size_of::<u16>()
                && unsafe { *name.0 } != 0
            {
                eligible.push(session.SessionId);
            }
            if !name.is_null() {
                unsafe { WTSFreeMemory(name.0.cast()) };
            }
        }
        unsafe { WTSFreeMemory(sessions.cast()) };
        let mut own = 0;
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut own) }.is_ok()
            && eligible.contains(&own)
        {
            return Some(own);
        }
        let console = unsafe { WTSGetActiveConsoleSessionId() };
        if eligible.contains(&console) {
            return Some(console);
        }
        // Never select an arbitrary RDP/desktop user by enumeration order.
        (eligible.len() == 1).then(|| eligible[0])
    }

    struct Scope {
        previous: Option<OwnedHandle>,
        _selected: Option<OwnedHandle>,
        sid: Option<String>,
        impersonating: bool,
    }

    impl Scope {
        fn acquire() -> Scope {
            let mut scope = Scope {
                previous: None,
                _selected: None,
                sid: None,
                impersonating: false,
            };
            let mut raw = HANDLE::default();
            if unsafe {
                OpenThreadToken(
                    GetCurrentThread(),
                    TOKEN_QUERY | TOKEN_IMPERSONATE,
                    true,
                    &mut raw,
                )
            }
            .is_ok()
            {
                scope.previous = Some(win::own(raw));
            } else if unsafe { GetLastError() } != ERROR_NO_TOKEN {
                return scope;
            }
            let process = match &scope.previous {
                Some(_) => None,
                None => {
                    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) }
                        .is_err()
                    {
                        return scope;
                    }
                    Some(win::own(raw))
                }
            };
            let Some((sid, system)) = get_token_user(win::borrow(
                scope.previous.as_ref().or(process.as_ref()).unwrap(),
            )) else {
                return scope;
            };
            if !system {
                // A nested scan must retain the outer scan's chosen user even if
                // console/session ownership changes while metadata is being read.
                scope.sid = Some(sid);
                return scope;
            }
            let Some(session) = get_interactive_session() else {
                return scope;
            };
            if unsafe { WTSQueryUserToken(session, &mut raw) }.is_err() {
                return scope;
            }
            let selected = win::own(raw);
            if let Some((sid, false)) = get_token_user(win::borrow(&selected)) {
                if unsafe { ImpersonateLoggedOnUser(win::borrow(&selected)) }.is_err() {
                    return scope;
                }
                scope.sid = Some(sid);
                scope.impersonating = true;
            }
            scope._selected = Some(selected);
            scope
        }
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            ACTIVE.set(None);
            if self.impersonating {
                let restored = match &self.previous {
                    Some(previous) => unsafe { SetThreadToken(None, Some(win::borrow(previous))) },
                    None => unsafe { RevertToSelf() },
                };
                // Continuing with an unknown thread identity could corrupt later
                // access checks. This matches the host's fail-closed impersonation rule.
                if restored.is_err() {
                    std::process::abort();
                }
            }
        }
    }

    /// Runs `read` as the interactive user, passing their SID, or None when there's no user to
    /// read as. A nested call reuses the outer one's user.
    pub fn with<T>(read: impl FnOnce(Option<&str>) -> T) -> T {
        if let Some(sid) = ACTIVE.with_borrow(Clone::clone) {
            return read(sid.as_deref());
        }
        let scope = Scope::acquire();
        ACTIVE.set(Some(scope.sid.clone()));
        let result = read(scope.sid.as_deref());
        drop(scope);
        result
    }

    /// Like `with`, but a missing user must not turn a deferred artwork read into SYSTEM access
    /// to a path previously supplied by a desktop user
    pub fn read<T: Default>(read: impl FnOnce() -> T) -> T {
        with(|sid| if sid.is_some() { read() } else { T::default() })
    }

    fn get_registry_path(hive: HKEY, key: &str, value: PCWSTR, view: u32) -> Option<PathBuf> {
        let key = HSTRING::from(key);
        let flags = windows::Win32::System::Registry::REG_ROUTINE_FLAGS(RRF_RT_REG_SZ.0 | view);
        let mut bytes = 0u32;
        let size = size_of::<u16>() as u32;
        if unsafe { RegGetValueW(hive, &key, value, flags, None, None, Some(&mut bytes)) }.is_err()
            || bytes <= size
            || bytes > 65536
            || !bytes.is_multiple_of(size)
        {
            return None;
        }
        let mut text = vec![0u16; (bytes / size) as usize + 1];
        if unsafe {
            RegGetValueW(
                hive,
                &key,
                value,
                flags,
                None,
                Some(text.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        }
        .is_err()
            || text[0] == 0
        {
            return None;
        }
        let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        Some(String::from_utf16_lossy(&text[..end]).into())
    }

    pub fn get_registry_roots(sid: Option<&str>) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        // An explicit loaded-user hive avoids cached SYSTEM HKCU and process-wide
        // RegOverridePredefKey races. Do not load profiles or fall back to .Default.
        if let Some(sid) = sid {
            roots.extend(get_registry_path(
                HKEY_USERS,
                &format!("{sid}\\Software\\Valve\\Steam"),
                w!("SteamPath"),
                0,
            ));
        }
        // Steam's installer may register only InstallPath in the 32-bit view.
        // Query both views explicitly; filesystem validation/deduplication stays
        // with the shared discovery code, alongside its existing folder fallbacks.
        for view in [RRF_SUBKEY_WOW6432KEY, RRF_SUBKEY_WOW6464KEY] {
            roots.extend(get_registry_path(
                HKEY_LOCAL_MACHINE,
                "SOFTWARE\\Valve\\Steam",
                w!("InstallPath"),
                view.0,
            ));
        }
        roots
    }
}
