//! Offline maintenance of explicit state snapshot copies: preparing recovery candidates without
//! touching the live state, and without parsing the host's profile

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString, c_int};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ring::digest::{SHA256, digest};
use serde::Deserialize;
use serde::de::{DeserializeSeed, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use crate::state;

const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIENTS: usize = 256;
const STALE_TOKEN: &str = "Snapshot changed or --expect-snapshot does not match inspection. Inspect the current copies again.";
const MISSING_OUTPUT: &str = "Preparation requires --output NEW_DIRECTORY.";

/// Never carries parser errors, certificates or arbitrary values
#[derive(Debug)]
struct Failure(&'static str);

type Result<T> = std::result::Result<T, Failure>;

fn require(condition: bool, message: &'static str) -> Result<()> {
    condition.then_some(()).ok_or(Failure(message))
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(digest(&SHA256, bytes))
}

/// Validates the opened object, not a separate path inspection. Special files can't block it.
fn read_snapshot(path: &Path) -> Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options
        .open(path)
        .map_err(|_| Failure("Could not open the snapshot."))?;
    let is_regular = file.metadata().is_ok_and(|metadata| {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return false;
            }
        }
        metadata.is_file()
    });
    require(
        is_regular,
        "Snapshot must be an existing regular file, not a link.",
    )?;
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure("Could not read the complete snapshot."))?;
    require(
        bytes.len() <= MAX_SNAPSHOT_BYTES,
        "Snapshot exceeds the 16 MiB recovery limit.",
    )?;
    Ok(bytes)
}

/// Any JSON of bounded depth without duplicate object keys
struct Bounded {
    depth: usize,
}

impl Bounded {
    fn descend<E: serde::de::Error>(&self) -> std::result::Result<Bounded, E> {
        if self.depth == 32 {
            return Err(E::custom("too deep"));
        }
        Ok(Bounded {
            depth: self.depth + 1,
        })
    }
}

impl<'de> DeserializeSeed<'de> for Bounded {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Bounded {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("JSON")
    }

    fn visit_unit<E>(self) -> std::result::Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Value, E> {
        Ok(value.into())
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Value, E> {
        Ok(value.into())
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Value, E> {
        Ok(value.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut items: A,
    ) -> std::result::Result<Value, A::Error> {
        let mut array = Vec::new();
        let is_deepest = self.depth == 32;
        loop {
            let seed = if is_deepest {
                Bounded { depth: 32 }
            } else {
                self.descend()?
            };
            match items.next_element_seed(seed)? {
                Some(_) if is_deepest => return Err(A::Error::custom("too deep")),
                Some(item) => array.push(item),
                None => return Ok(array.into()),
            }
        }
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut entries: A,
    ) -> std::result::Result<Value, A::Error> {
        let mut object = Map::new();
        while let Some(key) = entries.next_key::<String>()? {
            let value = entries.next_value_seed(self.descend()?)?;
            if object.insert(key, value).is_some() {
                return Err(A::Error::custom("duplicate key"));
            }
        }
        Ok(object.into())
    }
}

fn parse_snapshot(bytes: &[u8]) -> Result<Value> {
    let mut deserializer = serde_json::Deserializer::from_slice(strip_bom(bytes));
    Bounded { depth: 0 }
        .deserialize(&mut deserializer)
        .and_then(|value| deserializer.end().map(|()| value))
        .map_err(|_| Failure("Snapshot is not unambiguous, bounded JSON."))
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes)
}

/// Where each named-client record is. Removing by these spans keeps every other byte, like
/// unknown numbers, as it was.
fn find_records(bytes: &[u8]) -> Option<Vec<Range<usize>>> {
    #[derive(Deserialize)]
    struct Root<'a> {
        #[serde(borrow)]
        named_devices: Vec<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Snapshot<'a> {
        #[serde(borrow)]
        root: Root<'a>,
    }
    let snapshot: Snapshot = serde_json::from_slice(strip_bom(bytes)).ok()?;
    let start = bytes.as_ptr() as usize;
    Some(
        snapshot
            .root
            .named_devices
            .iter()
            .map(|record| {
                let begin = record.get().as_ptr() as usize - start;
                begin..begin + record.get().len()
            })
            .collect(),
    )
}

struct Analysis {
    candidate: Value,
    groups: Vec<Value>,
    /// Indices into the candidate's records of each group
    duplicates: Vec<Vec<usize>>,
    spans: Vec<Range<usize>>,
    /// The original index of each of the candidate's records
    source_indices: Vec<usize>,
    removed: BTreeSet<usize>,
    changed: bool,
}

fn get_records(tree: &mut Value) -> &mut Vec<Value> {
    tree["root"]["named_devices"].as_array_mut().unwrap()
}

fn is_enabled(record: &Value) -> bool {
    record
        .get("enabled")
        .and_then(state::get_flag)
        .unwrap_or(true)
}

fn is_primary_valid(tree: &Value) -> bool {
    state::parse_tree(tree.to_string().as_bytes())
        .is_some_and(|tree| state::is_valid_snapshot(&tree, false))
}

fn analyze(bytes: &[u8]) -> Result<Analysis> {
    let mut candidate = parse_snapshot(bytes)?;
    require(
        candidate["root"].is_object(),
        "Recovery requires an existing host identity and named-client state.",
    )?;
    require(
        candidate["root"]["named_devices"]
            .as_array()
            .is_some_and(|records| records.len() <= MAX_CLIENTS),
        "Recovery requires at most 256 named-client records.",
    )?;
    let boundary = "Could not identify named-client state boundaries.";
    let spans = find_records(bytes).ok_or(Failure(boundary))?;
    let records = std::mem::take(get_records(&mut candidate));
    require(spans.len() == records.len(), boundary)?;

    // The only lossless automatic case: an entire record repeated under the
    // same UUID. Different UUIDs can own settings elsewhere and need selection.
    let mut unique = Vec::new();
    let mut uuids: BTreeMap<String, usize> = BTreeMap::new();
    let mut source_indices = Vec::new();
    let mut removed = BTreeSet::new();
    for (index, record) in records.into_iter().enumerate() {
        let uuid = record["uuid"]
            .as_str()
            .ok_or(Failure("Invalid named-client UUID field."))?
            .to_owned();
        if let Some(first) = uuids.get(&uuid) {
            require(
                bytes[spans[*first].clone()] == bytes[spans[index].clone()],
                "Conflicting or nonidentical records share a UUID; automatic recovery is unavailable.",
            )?;
            removed.insert(index);
        } else {
            uuids.insert(uuid, index);
            source_indices.push(index);
            unique.push(record);
        }
    }
    *get_records(&mut candidate) = unique.clone();
    require(
        is_primary_valid(&candidate),
        "Snapshot has invalid host identity, credentials or client structure.",
    )?;
    let mut identities: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for (index, record) in unique.iter().enumerate() {
        let identity = record["cert"]
            .as_str()
            .and_then(state::identify)
            .ok_or(Failure("A named-client certificate is invalid."))?;
        identities.entry(identity).or_default().push(index);
    }
    let (mut groups, mut duplicates) = (Vec::new(), Vec::new());
    for (identity, indices) in identities {
        if indices.len() < 2 {
            continue;
        }
        let records: Vec<Value> = indices
            .iter()
            .map(|&index| {
                let record = &unique[index];
                json!({
                    "index": source_indices[index],
                    "uuid": record["uuid"],
                    "name": record["name"],
                    "enabled": is_enabled(record),
                })
            })
            .collect();
        groups.push(json!({ "certificate_sha256": hash(&identity), "records": records }));
        duplicates.push(indices);
    }
    Ok(Analysis {
        candidate,
        groups,
        duplicates,
        spans,
        source_indices,
        changed: !removed.is_empty(),
        removed,
    })
}

fn reconcile(analysis: &mut Analysis, keep: &[String]) -> Result<()> {
    let mut choices: HashSet<&str> = keep.iter().map(String::as_str).collect();
    require(
        choices.len() == keep.len(),
        "A survivor UUID was selected more than once.",
    )?;
    let records = get_records(&mut analysis.candidate);
    let mut remove = BTreeSet::new();
    for indices in &analysis.duplicates {
        let mut selected = None;
        for &index in indices {
            if choices.remove(records[index]["uuid"].as_str().unwrap_or_default()) {
                require(
                    selected.is_none(),
                    "Select exactly one existing UUID per duplicate-certificate group.",
                )?;
                selected = Some(index);
            }
        }
        let selected = selected.ok_or(Failure(
            "Select one existing survivor UUID for every duplicate-certificate group.",
        ))?;
        require(
            indices.iter().all(|&index| is_enabled(&records[index]))
                || !is_enabled(&records[selected]),
            "An existing revocation forbids an enabled survivor. Select a disabled record; reauthorize later through normal pairing.",
        )?;
        remove.extend(indices.iter().copied().filter(|&index| index != selected));
    }
    require(
        choices.is_empty(),
        "A selected UUID does not belong to a duplicate-certificate group.",
    )?;
    for &index in remove.iter().rev() {
        records.remove(index);
        analysis.removed.insert(analysis.source_indices[index]);
    }
    analysis.changed |= !remove.is_empty();
    require(
        is_primary_valid(&analysis.candidate),
        "Candidate still fails durable pairing-state validation; no recovery files were created.",
    )?;
    require(
        analysis.changed,
        "No duplicate named-client records need reconciliation.",
    )
}

fn create_candidate(bytes: &[u8], analysis: &Analysis) -> Result<Vec<u8>> {
    let spans = &analysis.spans;
    let removed: Vec<usize> = analysis.removed.iter().copied().collect();
    let mut result = bytes.to_vec();
    for run in removed.chunk_by(|a, b| a + 1 == *b).rev() {
        let (first, last) = (run[0], run[run.len() - 1]);
        let removal = if last + 1 < spans.len() {
            spans[first].start..spans[last + 1].start
        } else {
            require(first > 0, "Recovery must retain a named client.")?;
            spans[first - 1].end..spans[last].end
        };
        result.drain(removal);
    }
    require(
        parse_snapshot(&result)? == analysis.candidate,
        "Prepared state does not match the reviewed reconciliation.",
    )?;
    Ok(result)
}

#[cfg(windows)]
struct PrivateSecurity(windows::Win32::Security::SECURITY_ATTRIBUTES);

#[cfg(windows)]
impl PrivateSecurity {
    fn create() -> Result<Self> {
        use windows::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                windows::core::w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)"),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )
        }
        .map_err(|_| Failure("Could not create the private recovery security descriptor."))?;
        Ok(PrivateSecurity(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        }))
    }
}

#[cfg(windows)]
impl Drop for PrivateSecurity {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        unsafe { LocalFree(Some(HLOCAL(self.0.lpSecurityDescriptor))) };
    }
}

/// New output only: never rewrites the access of an existing object
fn create_private_directory(path: &Path) -> Result<()> {
    #[cfg(windows)]
    let created = {
        let security = PrivateSecurity::create()?;
        let path = windows::core::HSTRING::from(path);
        unsafe { windows::Win32::Storage::FileSystem::CreateDirectoryW(&path, Some(&security.0)) }
            .is_ok()
    };
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path).is_ok()
    };
    require(
        created,
        "Output must be a new private directory in an existing parent.",
    )
}

fn create_new_file(path: &Path) -> Result<File> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::io::FromRawHandle;
        use windows::Win32::Foundation::GENERIC_WRITE;
        use windows::Win32::Storage::FileSystem::{
            CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_SHARE_NONE,
        };
        // An explicit private ACL for every file too: a parent directory's inherited one can't
        // be trusted if its pathname was replaced meanwhile
        let security = PrivateSecurity::create()?;
        unsafe {
            CreateFileW(
                &windows::core::HSTRING::from(path),
                GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                Some(&security.0),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map(|handle| File::from_raw_handle(handle.0))
        }
        .ok()
    };
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()
    };
    file.ok_or(Failure("Could not create a new recovery file."))
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = create_new_file(path)?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| Failure("Could not persist recovery files; the incomplete output directory must not be used."))
}

fn format_report(mut report: Value) -> String {
    report.sort_all_objects();
    let mut text = String::new();
    for c in serde_json::to_string_pretty(&report).unwrap().chars() {
        if c < '\x7f' {
            text.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                text.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    text.push('\n');
    text
}

fn get_backup_path(source: &Path) -> PathBuf {
    let mut path = source.as_os_str().to_owned();
    path.push(".bak");
    path.into()
}

struct Options {
    expected: String,
    destination: OsString,
    keep: Vec<String>,
    accept_loss: bool,
    confirm_separate: bool,
}

/// Parses `--option value` pairs and, for the auxiliary state, its flags
fn parse_options(arguments: &[OsString], auxiliary: bool, inspects: bool) -> Result<Options> {
    let mut options = Options {
        expected: String::new(),
        destination: OsString::new(),
        keep: Vec::new(),
        accept_loss: false,
        confirm_separate: false,
    };
    let mut arguments = arguments.iter();
    while let Some(option) = arguments.next() {
        require(
            !inspects,
            if auxiliary {
                "Inspection does not accept reset options."
            } else {
                "Invalid recovery options."
            },
        )?;
        let option = option.to_str().unwrap_or_default();
        let flag = match option {
            "--accept-token-and-metadata-loss" => Some(&mut options.accept_loss),
            "--confirm-separate-auxiliary-state" => Some(&mut options.confirm_separate),
            _ => None,
        };
        if let Some(flag) = flag.filter(|flag| auxiliary && !**flag) {
            *flag = true;
            continue;
        }
        let unknown = Failure(if auxiliary {
            "Unknown, repeated or incomplete auxiliary recovery option."
        } else {
            "Unknown or repeated recovery option."
        });
        let Some(value) = arguments.next() else {
            return Err(if auxiliary {
                unknown
            } else {
                Failure("Invalid recovery options.")
            });
        };
        let text = value.to_string_lossy().into_owned();
        match option {
            "--keep" if !auxiliary => {
                require(
                    options.keep.len() < MAX_CLIENTS,
                    "Too many survivor selections.",
                )?;
                options.keep.push(text);
            }
            "--expect-snapshot" if options.expected.is_empty() => options.expected = text,
            "--output" if options.destination.is_empty() => {
                options.destination = value.to_owned();
            }
            _ => return Err(unknown),
        }
    }
    Ok(options)
}

/// Prepares a state without duplicate clients, bound to the inspected snapshot
fn recover_pairing(arguments: &[OsString]) -> Result<String> {
    let [operation, source, options @ ..] = arguments else {
        return Err(Failure(
            "Usage: --pairing-recovery inspect INPUT | prepare INPUT --expect-snapshot TOKEN --keep UUID [...] --output NEW_DIRECTORY",
        ));
    };
    let inspects = operation == "inspect";
    require(
        inspects || operation == "prepare",
        "Recovery operation must be inspect or prepare.",
    )?;
    let options = parse_options(options, false, inspects)?;
    let source = Path::new(source);
    let bytes = read_snapshot(source)?;
    let backup_path = get_backup_path(source);
    let backup = match fs::symlink_metadata(&backup_path) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => None,
        Err(_) => {
            return Err(Failure(
                "Recovery failed while reading, validating or writing snapshots; originals were not changed.",
            ));
        }
        Ok(_) => Some(read_snapshot(&backup_path)?),
    };
    let primary_hash = hash(&bytes);
    let backup_hash = backup
        .as_ref()
        .map_or_else(|| "missing".into(), |backup| hash(backup));
    let token = hash(format!("{primary_hash}:{backup_hash}").as_bytes());
    let mut analysis = analyze(&bytes)?;
    let mut report = json!({
        "schema_version": 1,
        "snapshot_token": token,
        "primary_sha256": primary_hash,
        "backup_sha256": backup_hash,
        "duplicate_groups": analysis.groups,
        "identical_uuid_duplicates_removed": analysis.changed,
    });
    if inspects {
        return Ok(format_report(report));
    }
    require(options.expected == token, STALE_TOKEN)?;
    require(!options.destination.is_empty(), MISSING_OUTPUT)?;
    reconcile(&mut analysis, &options.keep)?;
    let candidate = create_candidate(&bytes, &analysis)?;
    report["candidate_sha256"] = hash(&candidate).into();
    report["selected_uuids"] = options.keep.into();
    report["complete"] = true.into();
    let output = Path::new(&options.destination);
    create_private_directory(output)?;
    write_new_file(&output.join("primary.original.json"), &bytes)?;
    if let Some(backup) = &backup {
        write_new_file(&output.join("backup.original.json"), backup)?;
    }
    write_new_file(&output.join("sunshine_state.reconciled.json"), &candidate)?;
    // Published last. No complete manifest means the directory is incomplete.
    write_new_file(
        &output.join("recovery.json"),
        format_report(report).as_bytes(),
    )?;
    Ok("Recovery candidate prepared. Original snapshots were not changed. Review recovery.json before any offline installation.\n".into())
}

/// Prepares an explicit destructive reset of zero-filled auxiliary state
fn reset_auxiliary(arguments: &[OsString]) -> Result<String> {
    let [operation, source, options @ ..] = arguments else {
        return Err(Failure(
            "Usage: --auxiliary-recovery inspect INPUT | prepare-reset INPUT --expect-snapshot TOKEN --accept-token-and-metadata-loss --confirm-separate-auxiliary-state --output NEW_DIRECTORY",
        ));
    };
    let inspects = operation == "inspect";
    require(
        inspects || operation == "prepare-reset",
        "Auxiliary operation must be inspect or prepare-reset.",
    )?;
    let options = parse_options(options, true, inspects)?;
    let source = Path::new(source);
    // Zero-filled snapshots have no embedded identity. The name check catches
    // obvious mistakes; the operator must confirm configured path separation.
    require(
        source.file_name() == Some(OsStr::new("vibeshine_state.json")),
        "Use copies of the configured vibeshine_state.json and its .bak. Custom filenames are not supported.",
    )?;
    let bytes = read_snapshot(source)?;
    let backup = read_snapshot(&get_backup_path(source))?;
    require(
        bytes.iter().chain(&backup).all(|&byte| byte == 0),
        "Reset is limited to two existing empty or entirely zero-filled auxiliary snapshots. Nonzero, missing or unreadable state requires separate investigation; no files were changed.",
    )?;
    let primary_hash = hash(&bytes);
    let backup_hash = hash(&backup);
    let token = hash(format!("auxiliary-reset:{primary_hash}:{backup_hash}").as_bytes());
    let mut report = json!({
        "schema_version": 1,
        "operation": "auxiliary_reset_not_recovery",
        "snapshot_token": token,
        "primary_sha256": primary_hash,
        "backup_sha256": backup_hash,
        "lost_state": ["API tokens", "Web UI sessions", "application ID aliases", "display metadata", "crash dismissal and notification metadata"],
        "warning": "This cannot recover lost data. Verify the configured auxiliary file is separate from pairing state and Web UI credentials before preparing or installing a reset.",
    });
    if inspects {
        return Ok(format_report(report));
    }
    require(
        options.accept_loss,
        "Reset requires --accept-token-and-metadata-loss. Existing API tokens, Web UI sessions and auxiliary metadata cannot be recovered.",
    )?;
    require(
        options.confirm_separate,
        "Reset requires --confirm-separate-auxiliary-state after verifying the configured auxiliary and pairing paths differ.",
    )?;
    require(options.expected == token, STALE_TOKEN)?;
    require(!options.destination.is_empty(), MISSING_OUTPUT)?;
    // Explicit empty token containers also prevent startup migration from
    // resurrecting stale tokens retained in older primary-state snapshots.
    let candidate =
        "{\n  \"root\": {\n    \"api_tokens\": [],\n    \"session_tokens\": []\n  }\n}\n";
    let output = Path::new(&options.destination);
    create_private_directory(output)?;
    let files = [
        ("primary.original.json", bytes.as_slice()),
        ("backup.original.json", &backup),
        ("vibeshine_state.reset.json", candidate.as_bytes()),
        ("vibeshine_state.reset.json.bak", candidate.as_bytes()),
    ];
    for (name, contents) in files {
        write_new_file(&output.join(name), contents)?;
    }
    for (name, contents) in files {
        require(
            read_snapshot(&output.join(name))? == contents,
            "Output read-back verification failed; do not use the incomplete output directory.",
        )?;
    }
    report["candidate_sha256"] = hash(candidate.as_bytes()).into();
    report["operator_confirmed_separate_auxiliary_state"] = true.into();
    report["complete"] = true.into();
    // Complete manifest is published last, as for pairing recovery.
    write_new_file(
        &output.join("recovery.json"),
        format_report(report).as_bytes(),
    )?;
    Ok("Auxiliary RESET candidate prepared, not installed. No lost data was recovered. Original snapshots, pairing state and credentials were not changed. Review recovery.json before offline installation of both reset copies.\n".into())
}

/// The exit code of a recovery command, -1 for any other command line
#[unsafe(no_mangle)]
extern "C" fn rust_recovery_run() -> c_int {
    let mut arguments = std::env::args_os().skip(1);
    let run = match arguments.next() {
        Some(flag) if flag == "--pairing-recovery" => recover_pairing,
        Some(flag) if flag == "--auxiliary-recovery" => reset_auxiliary,
        _ => return -1,
    };
    let arguments: Vec<OsString> = arguments.collect();
    let is_unicode = cfg!(unix) || arguments.iter().all(|argument| argument.to_str().is_some());
    let result = require(is_unicode, "Recovery arguments contain invalid Unicode.")
        .and_then(|()| run(&arguments));
    match result {
        Ok(output) => {
            let _ = io::stdout().write_all(output.as_bytes());
            0
        }
        Err(Failure(message)) => {
            let _ = writeln!(io::stderr(), "{message}");
            2
        }
    }
}
