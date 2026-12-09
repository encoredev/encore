//! Running protoc plugins: protobuf's own generators, for a gRPC client's
//! messages (encore_parser ADR 0019).
//!
//! A generator asks for a plugin's files through [`run`], with the descriptor
//! set the parser stored and the files to generate. That builds the
//! `CodeGeneratorRequest` as `protoc` builds it, hands it to a [`Plugins`],
//! and reads the files out of the `CodeGeneratorResponse`. What runs the
//! plugin is the caller's: the daemon installs each as a component and runs
//! it with the app's runtime, tests run one staged at a path
//! ([`Commands`]), and [`NoPlugins`] is for callers whose generators need
//! none.
//!
//! The request is built as `protoc` 36 builds it, from protox's descriptors
//! rather than `protoc`'s, so that every plugin generates what it would
//! under `protoc`:
//!
//! - `file_to_generate` is the files asked for; `proto_file` is them and
//!   every file they import, transitively, dependencies first in the order
//!   `protoc` visits them, with options of source retention stripped (and
//!   their source locations); `source_file_descriptors` is the files to
//!   generate as they are, options and all.
//! - Each file is passed as the bytes the descriptor set has for it, so
//!   extension options a round trip through `prost_types` would drop
//!   survive: the request and response are messages of this module's own,
//!   with descriptors as bytes. `prost_types::compiler` also predates
//!   `source_file_descriptors` and the response's editions.
//! - The files to generate carry the source info the parser keeps for them,
//!   without which every generator drops the proto's comments. Their
//!   imports carry what the set has, which for the bundled well-known types
//!   is none; `protoc` would give theirs, which no generator reads for a file
//!   it does not generate.
//! - `compiler_version` is left unset: only `protoc-gen-go` reads it, for
//!   its header, which then says `protoc (unknown)`.
//! - A response whose `supported_features` lacks proto3 `optional` is
//!   refused for a file that uses it, as `protoc` refuses it, and so is one
//!   that inserts into another file (`insertion_point`), which no generator
//!   Encore runs does.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::process::Stdio;

use prost::Message as _;
use prost_reflect::{
    DescriptorPool, DynamicMessage, Kind, MessageDescriptor, ReflectMessage, Value,
};

use crate::{Error, GeneratedFile, Lang};

/// A protoc plugin Encore runs for a gRPC client's messages, installed as
/// the component [`component`](Self::component).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Plugin {
    /// protobuf-go's `protoc-gen-go`: a native binary.
    Go,
    /// protobuf-es's `protoc-gen-es`: one JavaScript file, run with Node.js
    /// or Bun.
    Es,
    /// protobuf-py's `protoc-gen-py`: pure-Python packages, run with Python.
    Py,
}

impl Plugin {
    pub const ALL: [Plugin; 3] = [Plugin::Go, Plugin::Es, Plugin::Py];

    /// The plugin that generates `lang`'s messages. Rust's are prost-build's,
    /// which runs in-process.
    pub fn for_lang(lang: Lang) -> Option<Plugin> {
        match lang {
            Lang::Go => Some(Plugin::Go),
            Lang::TypeScript => Some(Plugin::Es),
            Lang::Python => Some(Plugin::Py),
            Lang::Rust => None,
        }
    }

    /// The program's name, as `protoc` would name it: `protoc-gen-go`.
    pub fn name(self) -> &'static str {
        match self {
            Plugin::Go => "protoc-gen-go",
            Plugin::Es => "protoc-gen-es",
            Plugin::Py => "protoc-gen-py",
        }
    }

    /// The component it is installed as: `protoc-gen/go`.
    pub fn component(self) -> &'static str {
        match self {
            Plugin::Go => "protoc-gen/go",
            Plugin::Es => "protoc-gen/es",
            Plugin::Py => "protoc-gen/py",
        }
    }
}

impl std::fmt::Display for Plugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Runs protoc plugins for the generators: given an encoded
/// `CodeGeneratorRequest`, the encoded `CodeGeneratorResponse` the plugin
/// writes. An `Err` is why the plugin could not be run or failed (not
/// installed, exited non-zero), said for a user.
pub trait Plugins: Send + Sync {
    fn run(&self, plugin: Plugin, request: &[u8]) -> Result<Vec<u8>, String>;
}

/// Runs no plugin: for callers whose generators need none.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPlugins;

impl Plugins for NoPlugins {
    fn run(&self, plugin: Plugin, _request: &[u8]) -> Result<Vec<u8>, String> {
        Err(format!("{plugin} is not available here"))
    }
}

/// Runs each plugin as a command it is given: a program and its first
/// arguments (`["node", "/path/protoc-gen-es.js"]`), and the environment it
/// needs. What tests run staged plugins with.
#[derive(Debug, Clone, Default)]
pub struct Commands {
    commands: BTreeMap<Plugin, Command>,
}

/// One plugin's command.
#[derive(Debug, Clone)]
pub struct Command {
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The directory it runs in; the caller's when `None`.
    pub cwd: Option<std::path::PathBuf>,
}

impl Command {
    pub fn new(argv: impl IntoIterator<Item = impl Into<OsString>>) -> Self {
        Command {
            argv: argv.into_iter().map(Into::into).collect(),
            env: Vec::new(),
            cwd: None,
        }
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn current_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Runs the command with `request` on its stdin, returning its stdout.
    pub fn run(&self, plugin: Plugin, request: &[u8]) -> Result<Vec<u8>, String> {
        let (program, args) = self
            .argv
            .split_first()
            .ok_or_else(|| format!("{plugin} has an empty command"))?;
        let mut cmd = std::process::Command::new(program);
        if let Some(dir) = &self.cwd {
            cmd.current_dir(dir);
        }
        cmd.args(args)
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("starting {plugin} ({}): {e}", program.to_string_lossy()))?;
        // Written from a thread of its own: a plugin may write its response
        // before it has read all of the request.
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let input = request.to_vec();
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let output = child
            .wait_with_output()
            .map_err(|e| format!("running {plugin}: {e}"))?;
        // A plugin that exits early closes its stdin; what it said explains
        // that better than the broken pipe.
        let written = writer.join().unwrap_or(Ok(()));
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{plugin} failed ({}){}",
                output.status,
                match stderr.trim() {
                    "" => String::new(),
                    s => format!(": {s}"),
                }
            ));
        }
        written.map_err(|e| format!("writing {plugin}'s request: {e}"))?;
        Ok(output.stdout)
    }
}

/// The command that runs `plugin` as its component installs it, unpacked
/// in `dir`, with `runtime`: the program, and its first arguments, that runs
/// the plugin's script — `node` or `bun` for `protoc-gen-es`, a Python for
/// `protoc-gen-py` (which needs 3.11 or later). `protoc-gen-go` is a native
/// binary, which takes none.
///
/// The components hold (`.github/scripts/components.py` builds them):
///
/// - `protoc-gen/go`: `protoc-gen-go` (`.exe` on Windows), protobuf-go's
///   release binary.
/// - `protoc-gen/es`: `protoc-gen-es.cjs`, the plugin bundled with what it
///   imports into one CommonJS script.
/// - `protoc-gen/py`: the pure-Python packages it imports, as their wheels
///   install them (`protoc_gen_py/`, `protobuf/`, `typing_extensions.py`,
///   their `.dist-info`), which it is run with on its path. Isolated
///   (`-I`), so that nothing in the directory it runs in, or in the
///   environment, is imported in their place.
pub fn installed(plugin: Plugin, dir: &std::path::Path, runtime: &[OsString]) -> Command {
    match plugin {
        Plugin::Go => {
            Command::new([dir.join(format!("protoc-gen-go{}", std::env::consts::EXE_SUFFIX))])
        }
        Plugin::Es => Command::new(
            runtime
                .iter()
                .cloned()
                .chain([dir.join("protoc-gen-es.cjs").into_os_string()]),
        ),
        Plugin::Py => Command::new(runtime.iter().cloned().chain([
            OsString::from("-I"),
            OsString::from("-c"),
            // protobuf-py needs Python 3.11; an older one would fail at the
            // plugin's first `match` with a SyntaxError, which says nothing
            // of why.
            OsString::from(
                "import sys\n\
                 if sys.version_info < (3, 11):\n    \
                 sys.exit('protoc-gen-py needs Python 3.11 or later; ' + sys.executable \
                 + ' is Python ' + sys.version.split()[0])\n\
                 sys.path.insert(0, sys.argv[1])\n\
                 import protoc_gen_py\n\
                 protoc_gen_py.main()\n",
            ),
            dir.as_os_str().to_owned(),
        ])),
    }
}

impl Commands {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `plugin` with `command`.
    pub fn with(mut self, plugin: Plugin, command: Command) -> Self {
        self.commands.insert(plugin, command);
        self
    }
}

impl Plugins for Commands {
    fn run(&self, plugin: Plugin, request: &[u8]) -> Result<Vec<u8>, String> {
        self.commands
            .get(&plugin)
            .ok_or_else(|| format!("{plugin} is not available here"))?
            .run(plugin, request)
    }
}

/// What a generator asks a plugin for.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// An encoded `google.protobuf.FileDescriptorSet` holding the files to
    /// generate and everything they import, as the parser stores a gRPC
    /// entry's: compiled by protox, with source info for the entry's own
    /// files.
    pub descriptor_set: &'a [u8],
    /// The names of the files to generate, as the set names them
    /// (`conformance/v1/conformance.proto`).
    pub files: &'a [String],
    /// The plugin's parameter (`protoc --es_opt`), if any.
    pub parameter: &'a str,
}

/// Runs `plugin` on `request` through `plugins`, returning the files it
/// generates, paths relative to its output directory.
pub fn run(
    plugins: &dyn Plugins,
    plugin: Plugin,
    request: &Request<'_>,
) -> Result<Vec<GeneratedFile>, Error> {
    let built = build_request(request)?;
    let response = plugins
        .run(plugin, &built.encoded)
        .map_err(|message| Error::Plugin { plugin, message })?;
    read_response(plugin, &response, &built.optional)
}

/// A built `CodeGeneratorRequest`, and which of its files to generate use
/// proto3 `optional`.
pub struct BuiltRequest {
    pub encoded: Vec<u8>,
    pub optional: Vec<String>,
}

/// Builds the encoded `CodeGeneratorRequest` for `request`, as described
/// in the [module docs](self).
pub fn build_request(request: &Request<'_>) -> Result<BuiltRequest, Error> {
    let invalid = |e: &dyn std::fmt::Display| Error::InvalidDescriptorSet(e.to_string());
    let set = FileSet::decode(request.descriptor_set).map_err(|e| invalid(&e))?;
    let mut files: HashMap<String, (Vec<u8>, prost_types::FileDescriptorProto)> = HashMap::new();
    for raw in set.file {
        let file =
            prost_types::FileDescriptorProto::decode(raw.as_slice()).map_err(|e| invalid(&e))?;
        files.insert(file.name().to_string(), (raw, file));
    }

    // Dependencies first, as protoc's GetTransitiveDependencies visits them:
    // each file to generate in turn, its imports depth first, in import
    // order. With a stack of its own, each entry a file and the index of its
    // next import, so that however long a chain of imports is, it takes no
    // more of the thread's stack.
    let mut seen: HashSet<&str> = HashSet::new();
    let mut order: Vec<&str> = Vec::new();
    for name in request.files {
        let mut stack: Vec<(&str, usize)> = Vec::new();
        if seen.insert(name.as_str()) {
            stack.push((name.as_str(), 0));
        }
        while let Some((name, next)) = stack.pop() {
            let (_, file) = files.get(name).ok_or_else(|| {
                Error::InvalidDescriptorSet(format!("file {name:?} not found in descriptor set"))
            })?;
            match file.dependency.get(next) {
                Some(dep) => {
                    stack.push((name, next + 1));
                    if seen.insert(dep.as_str()) {
                        stack.push((dep.as_str(), 0));
                    }
                }
                None => order.push(name),
            }
        }
    }

    // The set's own descriptor.proto, when it has one, to read the
    // descriptors with: it knows every extension the set declares, and so
    // which options are of source retention.
    let pool = DescriptorPool::decode(request.descriptor_set).map_err(|e| invalid(&e))?;
    let file_desc = pool
        .get_message_by_name("google.protobuf.FileDescriptorProto")
        .unwrap_or_else(|| prost_types::FileDescriptorProto::default().descriptor());
    let proto_file = order
        .iter()
        .map(|name| strip_source_retention(&files[*name].0, &file_desc))
        .collect::<Result<Vec<_>, _>>()?;
    // In proto_file's order, as protoc gives them.
    let to_generate: HashSet<&str> = request.files.iter().map(String::as_str).collect();
    let source_file_descriptors = order
        .iter()
        .filter(|name| to_generate.contains(**name))
        .map(|name| files[*name].0.clone())
        .collect();
    let optional = request
        .files
        .iter()
        .filter(|name| uses_proto3_optional(&files[name.as_str()].1))
        .cloned()
        .collect();
    let encoded = CodeGeneratorRequest {
        file_to_generate: request.files.to_vec(),
        parameter: (!request.parameter.is_empty()).then(|| request.parameter.to_string()),
        proto_file,
        source_file_descriptors,
        compiler_version: None,
    }
    .encode_to_vec();
    Ok(BuiltRequest { encoded, optional })
}

/// The files of `plugin`'s encoded `CodeGeneratorResponse`. `optional` are
/// the generated files that use proto3 `optional`, which a plugin must say
/// it supports.
pub fn read_response(
    plugin: Plugin,
    response: &[u8],
    optional: &[String],
) -> Result<Vec<GeneratedFile>, Error> {
    let fail = |message: String| Error::Plugin { plugin, message };
    let response = CodeGeneratorResponse::decode(response)
        .map_err(|e| fail(format!("failed to decode plugin response: {e}")))?;
    if let Some(error) = response.error.filter(|e| !e.is_empty()) {
        return Err(fail(error));
    }
    if response.supported_features.unwrap_or(0) & FEATURE_PROTO3_OPTIONAL == 0
        && let Some(file) = optional.first()
    {
        return Err(fail(format!(
            "{file} is a proto3 file that contains optional fields, but {plugin} does \
                 not support them"
        )));
    }
    let mut files: Vec<GeneratedFile> = Vec::new();
    for file in response.file {
        if file
            .insertion_point
            .as_deref()
            .is_some_and(|p| !p.is_empty())
        {
            return Err(fail(format!(
                "plugin insertion points (into {:?}) are not supported",
                file.name()
            )));
        }
        let content = file.content.unwrap_or_default();
        match file.name.filter(|n| !n.is_empty()) {
            Some(path) => files.push(GeneratedFile {
                path,
                contents: content,
            }),
            // A file without a name continues the one before it.
            None => match files.last_mut() {
                Some(last) => last.contents.push_str(&content),
                None => return Err(fail("first generated file has no name".to_string())),
            },
        }
    }
    Ok(files)
}

/// `CodeGeneratorResponse.Feature.FEATURE_PROTO3_OPTIONAL`.
const FEATURE_PROTO3_OPTIONAL: u64 = 1;

/// `FieldOptions.OptionRetention.RETENTION_SOURCE`.
const RETENTION_SOURCE: i32 = 2;

/// Whether a field of `file` is a proto3 `optional` one.
fn uses_proto3_optional(file: &prost_types::FileDescriptorProto) -> bool {
    fn message(m: &prost_types::DescriptorProto) -> bool {
        m.field.iter().any(|f| f.proto3_optional())
            || m.extension.iter().any(|f| f.proto3_optional())
            || m.nested_type.iter().any(message)
    }
    file.message_type.iter().any(message) || file.extension.iter().any(|f| f.proto3_optional())
}

/// `raw`, an encoded `FileDescriptorProto`, with its options of source
/// retention taken out, and its source locations of them: what `protoc`
/// gives a plugin in `proto_file`. Its own bytes when it has none.
fn strip_source_retention(raw: &[u8], file_desc: &MessageDescriptor) -> Result<Vec<u8>, Error> {
    let mut file = DynamicMessage::decode(file_desc.clone(), raw)
        .map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
    let mut stripped = Vec::new();
    strip_message(&mut file, false, &mut Vec::new(), &mut stripped);
    if stripped.is_empty() {
        return Ok(raw.to_vec());
    }
    // The locations of what was taken out, and of everything in it.
    if let Some(info) = file
        .get_field_by_name_mut("source_code_info")
        .and_then(Value::as_message_mut)
        && let Some(Value::List(locations)) = info.get_field_by_name_mut("location")
    {
        locations.retain(|location| {
            let path: Vec<i32> = location
                .as_message()
                .and_then(|l| l.get_field_by_name("path"))
                .and_then(|p| {
                    p.as_list()
                        .map(|l| l.iter().filter_map(Value::as_i32).collect())
                })
                .unwrap_or_default();
            !stripped.iter().any(|s| path.starts_with(s))
        });
    }
    Ok(file.encode_to_vec())
}

/// Takes the options of source retention out of `msg`, at `path` in its
/// file, adding the path of each to `stripped`. `options` says whether
/// `msg` is (in) an options message, whose fields and extensions are the
/// options.
fn strip_message(
    msg: &mut DynamicMessage,
    options: bool,
    path: &mut Vec<i32>,
    stripped: &mut Vec<Vec<i32>>,
) {
    let desc = msg.descriptor();
    let name = desc.full_name();
    // Source info holds no options.
    if name == "google.protobuf.SourceCodeInfo" {
        return;
    }
    let options = options || is_options(&desc);
    let fields: Vec<_> = msg.fields().map(|(f, _)| f).collect();
    for field in fields {
        let number = field.number() as i32;
        if options && source_retention(&field.options()) {
            path.push(number);
            stripped.push(path.clone());
            path.pop();
            msg.clear_field(&field);
            continue;
        }
        if !matches!(field.kind(), Kind::Message(_)) || field.is_map() {
            continue;
        }
        path.push(number);
        let before = stripped.len();
        strip_value(msg.get_field_mut(&field), options, path, stripped);
        path.pop();
        // An options message left empty is gone, as protoc leaves it.
        let emptied = stripped.len() > before
            && msg
                .get_field(&field)
                .as_message()
                .is_some_and(|m| is_options(&m.descriptor()) && is_empty(m));
        if emptied {
            msg.clear_field(&field);
        }
    }
    if !options {
        return;
    }
    let extensions: Vec<_> = msg.extensions().map(|(e, _)| e).collect();
    for extension in extensions {
        let number = extension.number() as i32;
        path.push(number);
        if source_retention(&extension.options()) {
            stripped.push(path.clone());
            msg.clear_extension(&extension);
        } else if matches!(extension.kind(), Kind::Message(_)) && !extension.is_map() {
            strip_value(msg.get_extension_mut(&extension), options, path, stripped);
        }
        path.pop();
    }
}

/// Whether `desc` is one of descriptor.proto's options messages.
fn is_options(desc: &MessageDescriptor) -> bool {
    desc.package_name() == "google.protobuf" && desc.name().ends_with("Options")
}

fn is_empty(msg: &DynamicMessage) -> bool {
    msg.fields().next().is_none()
        && msg.extensions().next().is_none()
        && msg.unknown_fields().next().is_none()
}

/// [`strip_message`] for a message field's value: one message, or a list
/// of them, each at its index.
fn strip_value(
    value: &mut Value,
    options: bool,
    path: &mut Vec<i32>,
    stripped: &mut Vec<Vec<i32>>,
) {
    match value {
        Value::Message(m) => strip_message(m, options, path, stripped),
        Value::List(items) => {
            for (i, item) in items.iter_mut().enumerate() {
                if let Value::Message(m) = item {
                    path.push(i as i32);
                    strip_message(m, options, path, stripped);
                    path.pop();
                }
            }
        }
        _ => {}
    }
}

/// Whether a field whose `FieldOptions` are `options` is of source retention.
fn source_retention(options: &DynamicMessage) -> bool {
    options
        .get_field_by_name("retention")
        .and_then(|v| v.as_enum_number())
        == Some(RETENTION_SOURCE)
}

/// `raw`, an encoded `FileDescriptorSet`, without source info: what the
/// generators that embed or compile the set (rather than run a plugin) are
/// given, so that what they write does not depend on it.
pub(crate) fn without_source_info(raw: &[u8]) -> Result<Vec<u8>, Error> {
    let mut set = FileSet::decode(raw).map_err(|e| Error::InvalidDescriptorSet(e.to_string()))?;
    for file in &mut set.file {
        if let Some(stripped) = without_field(file, SOURCE_CODE_INFO) {
            *file = stripped;
        }
    }
    Ok(set.encode_to_vec())
}

/// `FileDescriptorProto.source_code_info`.
const SOURCE_CODE_INFO: u64 = 9;

/// `msg`, an encoded message, without its field `number`, or `None` when it
/// has none (or holds a group, which descriptors never do).
fn without_field(msg: &[u8], number: u64) -> Option<Vec<u8>> {
    fn varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *buf.get(*pos)?;
            *pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut out = Vec::with_capacity(msg.len());
    let mut pos = 0;
    let mut found = false;
    while pos < msg.len() {
        let start = pos;
        let key = varint(msg, &mut pos)?;
        match key & 7 {
            0 => {
                varint(msg, &mut pos)?;
            }
            1 => pos += 8,
            2 => {
                let len = usize::try_from(varint(msg, &mut pos)?).ok()?;
                pos = pos.checked_add(len)?;
            }
            5 => pos += 4,
            _ => return None,
        }
        if pos > msg.len() {
            return None;
        }
        if key >> 3 == number {
            found = true;
        } else {
            out.extend_from_slice(&msg[start..pos]);
        }
    }
    found.then_some(out)
}

/// A `google.protobuf.FileDescriptorSet`, its files as their bytes.
#[derive(Clone, PartialEq, prost::Message)]
struct FileSet {
    #[prost(bytes = "vec", repeated, tag = "1")]
    file: Vec<Vec<u8>>,
}

/// `google.protobuf.compiler.CodeGeneratorRequest`, its descriptors as their
/// bytes.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CodeGeneratorRequest {
    #[prost(string, repeated, tag = "1")]
    pub file_to_generate: Vec<String>,
    #[prost(string, optional, tag = "2")]
    pub parameter: Option<String>,
    #[prost(bytes = "vec", repeated, tag = "15")]
    pub proto_file: Vec<Vec<u8>>,
    #[prost(bytes = "vec", repeated, tag = "17")]
    pub source_file_descriptors: Vec<Vec<u8>>,
    #[prost(message, optional, tag = "3")]
    pub compiler_version: Option<Version>,
}

/// `google.protobuf.compiler.Version`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Version {
    #[prost(int32, optional, tag = "1")]
    pub major: Option<i32>,
    #[prost(int32, optional, tag = "2")]
    pub minor: Option<i32>,
    #[prost(int32, optional, tag = "3")]
    pub patch: Option<i32>,
    #[prost(string, optional, tag = "4")]
    pub suffix: Option<String>,
}

/// `google.protobuf.compiler.CodeGeneratorResponse`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct CodeGeneratorResponse {
    #[prost(string, optional, tag = "1")]
    pub error: Option<String>,
    #[prost(uint64, optional, tag = "2")]
    pub supported_features: Option<u64>,
    #[prost(int32, optional, tag = "3")]
    pub minimum_edition: Option<i32>,
    #[prost(int32, optional, tag = "4")]
    pub maximum_edition: Option<i32>,
    #[prost(message, repeated, tag = "15")]
    pub file: Vec<ResponseFile>,
}

/// `google.protobuf.compiler.CodeGeneratorResponse.File`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct ResponseFile {
    #[prost(string, optional, tag = "1")]
    pub name: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub insertion_point: Option<String>,
    #[prost(string, optional, tag = "15")]
    pub content: Option<String>,
    #[prost(bytes = "vec", optional, tag = "16")]
    pub generated_code_info: Option<Vec<u8>>,
}

#[cfg(test)]
mod tests;
