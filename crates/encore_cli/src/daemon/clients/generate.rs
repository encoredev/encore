//! Generating every consumer's clients from the parse's surfaces (parser
//! ADR 0019): what the parser computed as
//! `SessionOutput::{service_clients, gateway_clients, suite_clients}`, turned
//! into files with `encore_clientgen`.
//!
//! A target's client is generated once for every consumer of a language,
//! and a gateway's once for every frontend, as the parser's queries were
//! keyed. Across parses, a client is cached by a hash of what it is
//! generated from (its surface, the consumer's language) and of the
//! generators' versions (this Encore's, and the protoc plugins' it pins),
//! which together determine its files: a parse that leaves a surface as it
//! was generates nothing again.
//!
//! What cannot be generated is reported as the parser reported it before:
//! an `ENC0021` (`ClientGenFailed`) diagnostic, anchored to the
//! `encore.service.json` of the target whose spec it is about (or of the
//! consumer, for two clients that would be one file). The caller adds them
//! to the parse's own (`super::generate`), so that `status`, a run's
//! problems and a build or test that refuses to start all say so, and the
//! last good `encore_gen` stays on disk.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use encore_clientgen::plugin::Plugins;
use encore_clientgen::{GeneratedFile, SpecInput, SpecKind};
use encore_parser::SessionOutput;
use encore_parser::ir::{self, ClientTarget, ErrorCode, GatewaySurface, ServiceLang};
use sha2::{Digest, Sha256};

/// One target's client in one language: a file per spec, and in Python,
/// Rust and TypeScript the package or module holding them. Every client is
/// named after its `api` entry: a Python, Rust or TypeScript module after
/// the entry, a Go package after the target and the entry, which the file
/// names carry (`catalogopenapi.go`) and the materializer names a package
/// directory after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// The service the client calls.
    pub target: String,
    pub files: Vec<GeneratedFile>,
    /// The files it shares with the consumer's other clients, by their path
    /// in the consumer's `encore_gen`, each once
    /// (`encore_clientgen::GeneratedClient::shared`).
    pub shared: Vec<GeneratedFile>,
}

/// What generating a parse's clients made, by consumer.
#[derive(Debug, Default)]
pub struct Generated {
    /// Each consumer service's clients, by its name.
    pub services: BTreeMap<String, Vec<Arc<Client>>>,
    /// Each frontend's Gateway Clients with files, by the frontend's name
    /// (the hosting service's, when service-hosted).
    pub frontends: BTreeMap<String, Vec<GatewayFiles>>,
    /// Each system test suite's clients, by its name.
    pub suites: BTreeMap<String, SuiteGenerated>,
}

/// A suite's generated clients.
#[derive(Debug, Default)]
pub struct SuiteGenerated {
    pub clients: Vec<Arc<Client>>,
    pub gateways: Vec<GatewayFiles>,
}

/// One gateway's client: its files, none when nothing is exposed on it.
#[derive(Debug, Clone)]
pub struct GatewayFiles {
    pub gateway: String,
    pub files: Arc<Vec<GeneratedFile>>,
}

/// What could not be generated, as diagnostics, and the files they point
/// into (each consumer's or target's config), by `file_id`, to render them
/// with.
#[derive(Debug, Default)]
pub struct Problems {
    pub diagnostics: Vec<ir::Diagnostic>,
    pub files: BTreeMap<u32, encore_parser::FileInput>,
}

impl Problems {
    fn add(&mut self, message: String, anchor: Option<&ir::Anchor>) {
        if let Some(anchor) = anchor {
            self.files.entry(anchor.range.file_id).or_insert_with(|| {
                encore_parser::FileInput::new(
                    anchor.path.clone(),
                    anchor.text.clone(),
                    encore_parser::FileRole::EncoreService,
                )
            });
        }
        self.diagnostics.push(ir::Diagnostic::error(
            ErrorCode::ClientGenFailed,
            message,
            anchor.map(|a| a.range),
        ));
    }
}

/// What runs the protoc plugins of the generators, for a consumer in `root`
/// whose clients are in `lang` (the plugins of a language run with the
/// consumer's runtime: see [`super::plugins`]).
pub trait PluginsFor {
    fn plugins(&self, root: &Path, lang: ServiceLang) -> Box<dyn Plugins>;
}

/// Generates the clients of every consumer of `out`, a clean parse: each
/// service's, file frontend's and system test suite's.
pub fn generate(out: &SessionOutput, plugins: &dyn PluginsFor) -> (Generated, Problems) {
    let mut run = Run {
        plugins,
        problems: Problems::default(),
        targets: HashMap::new(),
        gateways: HashMap::new(),
    };
    let mut generated = Generated::default();
    let roots: BTreeMap<&str, &str> = out
        .metadata
        .services
        .iter()
        .map(|s| (s.name.as_str(), s.root_dir.as_str()))
        .collect();

    for consumer in &out.service_clients {
        let root = roots
            .get(consumer.service.as_str())
            .copied()
            .unwrap_or_default();
        let clients = run.clients_of(
            &format!("service {:?}", consumer.service),
            &consumer.anchor,
            Path::new(root),
            consumer.lang,
            consumer.go_gen_import_path.as_deref(),
            &consumer.clients,
        );
        generated.services.insert(consumer.service.clone(), clients);
    }
    for frontend in &out.gateway_clients {
        let gateways = frontend
            .gateways
            .iter()
            .map(|g| run.gateway(g, Path::new(&frontend.root_dir), false))
            .filter(|g| !g.files.is_empty())
            .collect();
        generated
            .frontends
            .insert(frontend.frontend.clone(), gateways);
    }
    for suite in &out.suite_clients {
        let root = Path::new(&suite.root_dir);
        let clients = run.clients_of(
            &format!("system test suite {:?}", suite.suite),
            &suite.anchor,
            root,
            suite.lang,
            suite.go_gen_import_path.as_deref(),
            &suite.clients,
        );
        let gateways = suite
            .gateways
            .iter()
            .map(|g| run.suite_gateway(g, root))
            .filter(|g| !g.files.is_empty())
            .collect();
        generated
            .suites
            .insert(suite.suite.clone(), SuiteGenerated { clients, gateways });
    }
    cache().lock().unwrap().prune();
    (generated, run.problems)
}

/// Within one parse, consumers of the same service share its specs but
/// can supply different GraphQL operations. Hash just the distinguishing
/// inputs for this lookup. Equality still checks the entire surface.
#[derive(PartialEq, Eq)]
struct RunTarget<'a> {
    lang: ServiceLang,
    go_gen: Option<&'a str>,
    surface: &'a ir::ClientSurface,
}

impl Hash for RunTarget<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.lang.hash(state);
        self.go_gen.hash(state);
        self.surface.service.hash(state);
        for spec in &self.surface.specs {
            spec.graphql_documents.hash(state);
        }
    }
}

/// One generation of a parse's clients.
struct Run<'a> {
    plugins: &'a dyn PluginsFor,
    problems: Problems,
    /// Each target's client in each language, for a Go consumer by where its
    /// `encore_gen` is imported from, as this run generated it: `None` when
    /// it has none, or failed, which was reported once.
    targets: HashMap<RunTarget<'a>, Option<Arc<Client>>>,
    /// Each gateway's client, and a suite's of it (keyed by full surface hash).
    gateways: HashMap<[u8; 32], Option<Arc<Vec<GeneratedFile>>>>,
}

impl<'a> Run<'a> {
    /// The `lang` clients of `consumer` (a service or a suite, as a message
    /// names it, configured at `anchor`, in `root`, its `encore_gen`
    /// imported from `go_gen` in Go) of `targets`.
    fn clients_of(
        &mut self,
        consumer: &str,
        anchor: &ir::Anchor,
        root: &Path,
        lang: ServiceLang,
        go_gen: Option<&'a str>,
        targets: &'a [ClientTarget],
    ) -> Vec<Arc<Client>> {
        let mut clients: Vec<Arc<Client>> = Vec::new();
        let mut landed = Landed::new();
        for target in targets {
            let Some(client) = self.target(target, root, lang, go_gen) else {
                continue;
            };
            if let Some(clash) = clash(&landed, lang, &client) {
                self.problems.add(
                    format!(
                        "cannot generate the {} clients of {consumer}: {clash}",
                        clientgen_lang(lang),
                    ),
                    Some(anchor),
                );
                continue;
            }
            for (path, shared) in client_paths(lang, &client) {
                landed.insert(path, (client.clone(), shared));
            }
            clients.push(client);
        }
        clients
    }

    /// `target`'s client in `lang`, generated for a consumer in `root`
    /// (whose `encore_gen` is imported from `go_gen`, in Go).
    fn target(
        &mut self,
        target: &'a ClientTarget,
        root: &Path,
        lang: ServiceLang,
        go_gen: Option<&'a str>,
    ) -> Option<Arc<Client>> {
        let input = RunTarget {
            lang,
            go_gen,
            surface: &target.surface,
        };
        if let Some(done) = self.targets.get(&input) {
            return done.clone();
        }
        // Only the cross-parse cache needs the full SHA-256 key.
        let key = client_key(lang, go_gen, &target.surface);
        let cached = cache().lock().unwrap().clients.get(&key);
        let client = match cached {
            Some(client) => client,
            None => {
                let plugins = self.plugins.plugins(root, lang);
                let before = self.problems.diagnostics.len();
                let client =
                    target_client(target, lang, go_gen, plugins.as_ref(), &mut self.problems);
                // Only what generated whole is kept: a failure may be a
                // plugin not installed yet.
                if self.problems.diagnostics.len() == before {
                    cache().lock().unwrap().clients.insert(key, client.clone());
                }
                client
            }
        };
        self.targets.insert(input, client.clone());
        client
    }

    /// `gateway`'s client for a frontend in `root`. Its files are empty when
    /// nothing is exposed, or it could not be generated, which is reported
    /// once.
    fn gateway(
        &mut self,
        gateway: &GatewaySurface,
        root: &Path,
        system_test: bool,
    ) -> GatewayFiles {
        let key = gateway_key(gateway, system_test);
        let files = match self.gateways.get(&key) {
            Some(done) => done.clone(),
            None => {
                let files = self.generate_gateway(gateway, root, system_test);
                self.gateways.insert(key, files.clone());
                files
            }
        };
        GatewayFiles {
            gateway: gateway.gateway.clone(),
            files: files.unwrap_or_default(),
        }
    }

    /// `gateway`'s client for a system test suite in `root`: the frontends'
    /// with a suite's defaults (the gateway's URL in the test session, and
    /// the test each request is made for), so a test constructs it with no
    /// options. Empty when the frontends' is: what cannot be generated is
    /// reported once, for that.
    fn suite_gateway(&mut self, gateway: &GatewaySurface, root: &Path) -> GatewayFiles {
        let plain = self.gateway(gateway, root, false);
        if plain.files.is_empty() {
            return plain;
        }
        let key = gateway_key(gateway, true);
        if !self.gateways.contains_key(&key) {
            // Its failure is the plain one's, which generated a moment ago:
            // the suite then gets that.
            let mut quiet = Problems::default();
            let files = self.generate_gateway_into(gateway, root, true, &mut quiet);
            self.gateways
                .insert(key, files.or_else(|| Some(plain.files.clone())));
        }
        GatewayFiles {
            gateway: gateway.gateway.clone(),
            files: self.gateways[&key].clone().unwrap_or_default(),
        }
    }

    fn generate_gateway(
        &mut self,
        gateway: &GatewaySurface,
        root: &Path,
        system_test: bool,
    ) -> Option<Arc<Vec<GeneratedFile>>> {
        let mut problems = std::mem::take(&mut self.problems);
        let files = self.generate_gateway_into(gateway, root, system_test, &mut problems);
        self.problems = problems;
        files
    }

    /// Generates `gateway`'s client, reporting what fails in `problems`.
    fn generate_gateway_into(
        &self,
        gateway: &GatewaySurface,
        root: &Path,
        system_test: bool,
        problems: &mut Problems,
    ) -> Option<Arc<Vec<GeneratedFile>>> {
        let key = gateway_key(gateway, system_test);
        if let Some(files) = cache().lock().unwrap().gateways.get(&key) {
            return Some(files);
        }
        let gql_docs: Vec<Vec<Vec<encore_clientgen::GraphQlDocument<'_>>>> = gateway
            .services
            .iter()
            .map(|target| target.surface.specs.iter().map(graphql_documents).collect())
            .collect();
        let services: Vec<encore_clientgen::gateway::GatewayService<'_>> = gateway
            .services
            .iter()
            .zip(&gql_docs)
            .map(
                |(target, svc_docs)| encore_clientgen::gateway::GatewayService {
                    name: &target.surface.service,
                    specs: target
                        .surface
                        .specs
                        .iter()
                        .zip(svc_docs)
                        .filter_map(|(spec, docs)| {
                            let (input, _) = spec_input(spec, docs)?;
                            Some(encore_clientgen::gateway::GatewaySpec {
                                input,
                                grpc_methods: spec.grpc_methods.as_deref(),
                            })
                        })
                        .collect(),
                },
            )
            .collect();
        let plugins = self.plugins.plugins(root, ServiceLang::TypeScript);
        let result = encore_clientgen::gateway::generate_gateway_client_with(
            &encore_clientgen::gateway::GatewayClientRequest {
                gateway: &gateway.gateway,
                system_test,
                services,
            },
            plugins.as_ref(),
        );
        match result {
            Ok(out) => {
                let files = Arc::new(out.files);
                cache().lock().unwrap().gateways.insert(key, files.clone());
                Some(files)
            }
            Err(err) => {
                // Anchored to the offending service's config: the fix (the
                // spec) is there.
                let service = match &err {
                    encore_clientgen::Error::GatewayMemberCollision { service, .. }
                    | encore_clientgen::Error::GatewayService { service, .. } => {
                        Some(service.as_str())
                    }
                    _ => None,
                };
                let anchor = service.and_then(|s| {
                    gateway
                        .services
                        .iter()
                        .find(|t| t.surface.service == s)
                        .map(|t| &t.anchor)
                });
                problems.add(
                    format!(
                        "cannot generate the {:?} gateway client: {err}",
                        gateway.gateway
                    ),
                    anchor,
                );
                None
            }
        }
    }
}

/// Where each file of a consumer's clients lands in its `encore_gen`, and
/// the client it is from, with the index of the shared file for one of
/// those.
type Landed = BTreeMap<PathBuf, (Arc<Client>, Option<usize>)>;

/// The paths `client`'s files land at in a `lang` consumer's `encore_gen`:
/// its own, and then its shared ones, with their index.
fn client_paths(
    lang: ServiceLang,
    client: &Client,
) -> impl Iterator<Item = (PathBuf, Option<usize>)> + '_ {
    let own = client
        .files
        .iter()
        .map(move |f| (super::client_path(lang, &f.path), None));
    let shared = client
        .shared
        .iter()
        .enumerate()
        .map(|(i, f)| (PathBuf::from(&f.path), Some(i)));
    own.chain(shared)
}

/// Why `client` cannot be one of the `lang` clients that have `landed`, if
/// it cannot: a file of it would be at the path of another client's, other
/// than a shared file both give alike. A Go package is named after its
/// service and API, so two services' can still spell one (`catalog` +
/// `openapi`, `catalogopen` + `api`); and two specs that import one `.proto`
/// file must give it alike, since the consumer has it once.
fn clash(landed: &Landed, lang: ServiceLang, client: &Client) -> Option<String> {
    let mut own = BTreeSet::new();
    for (path, shared) in client_paths(lang, client) {
        let target = &client.target;
        let path_shown = path.display();
        if !own.insert(path.clone()) {
            return Some(format!(
                "client for {target:?} outputs {path_shown} as both a client-specific file and a \
                 shared file"
            ));
        }
        let Some((other, other_shared)) = landed.get(&path) else {
            continue;
        };
        let prev = &other.target;
        return Some(match (*other_shared, shared) {
            (Some(a), Some(b)) => {
                if other.shared[a].contents == client.shared[b].contents {
                    continue;
                }
                format!(
                    "clients for {prev:?} and {target:?} generated conflicting versions of shared file \
                     {path_shown}; the source .proto files must match across both services' specs"
                )
            }
            (None, None) => format!(
                "clients for {prev:?} and {target:?} both write to {path_shown}; choose a distinct \
                 \"name\" in one of their \"api\" entries"
            ),
            _ => format!(
                "clients for {prev:?} and {target:?} conflict at {path_shown} (one generates it as \
                 a client-specific file and the other as a shared file)"
            ),
        });
    }
    None
}

/// Generates `target`'s client in `lang` (for a consumer whose `encore_gen`
/// is imported from `go_gen`, in Go): a client per spec, and the package
/// holding them. `None` when no spec generated one; each that failed is
/// reported.
fn target_client(
    target: &ClientTarget,
    lang: ServiceLang,
    go_gen: Option<&str>,
    plugins: &dyn Plugins,
    problems: &mut Problems,
) -> Option<Arc<Client>> {
    let surface = &target.surface;
    let anchor = Some(&target.anchor);
    let mut files: Vec<GeneratedFile> = Vec::new();
    // The entry each file came from, to name it when another collides.
    let mut file_entries: BTreeMap<String, String> = BTreeMap::new();
    // The files the client shares with the consumer's others, once each,
    // and the entry each came from first.
    let mut shared: Vec<GeneratedFile> = Vec::new();
    let mut shared_entries: BTreeMap<String, (u32, usize)> = BTreeMap::new();
    let mut modules = Vec::new();
    for spec in &surface.specs {
        let docs = graphql_documents(spec);
        let Some((input, kind)) = spec_input(spec, &docs) else {
            continue;
        };
        let request = encore_clientgen::Request {
            lang: clientgen_lang(lang),
            service_name: &surface.service,
            spec: input,
            options: encore_clientgen::Options {
                api_name: Some(spec.name.clone()),
                go_gen_import_path: go_gen.map(str::to_string),
                ..Default::default()
            },
        };
        let out = match encore_clientgen::generate_with(&request, plugins) {
            Ok(out) => out,
            Err(err) => {
                problems.add(
                    format!(
                        "cannot generate a {} client for service {:?} ({}, {:?}): {err}",
                        request.lang,
                        surface.service,
                        entry_of(spec),
                        spec.name,
                    ),
                    anchor,
                );
                continue;
            }
        };
        // Distinct names can still name one file, once a language's spelling
        // of them is the same (`import` and `import_`, `my-api` and `my_api`,
        // or in Go `my-api` and `myapi`).
        if let Some((path, prev)) = out
            .files
            .iter()
            .find_map(|f| file_entries.get(&f.path).map(|prev| (&f.path, prev)))
        {
            problems.add(
                format!(
                    "cannot generate {} client for service {:?}: {prev} and {} both write to {path}; \
                     choose a distinct \"name\" in \"api\".\"specs\"",
                    request.lang,
                    surface.service,
                    entry_of(spec),
                ),
                anchor,
            );
            continue;
        }
        // Two entries can import one `.proto` file, which the client has
        // once, so they must give it alike.
        if let Some((path, prev)) = out.shared.iter().find_map(|f| {
            shared_entries
                .get(&f.path)
                .filter(|(_, i)| shared[*i].contents != f.contents)
                .map(|(prev, _)| (&f.path, *prev))
        }) {
            problems.add(
                format!(
                    "cannot generate {} client for service {:?}: \"api\".\"specs\"[{prev}] and \
                     \"api\".\"specs\"[{}] generated conflicting versions of shared file {path}; the \
                     source .proto files must match in both",
                    request.lang, surface.service, spec.spec_index,
                ),
                anchor,
            );
            continue;
        }
        for f in out.files {
            file_entries.insert(f.path.clone(), entry_of(spec));
            files.push(f);
        }
        for f in out.shared {
            if !shared_entries.contains_key(&f.path) {
                shared_entries.insert(f.path.clone(), (spec.spec_index, shared.len()));
                shared.push(f);
            }
        }
        modules.push((spec.name.clone(), kind));
    }
    if modules.is_empty() {
        return None;
    }
    // A Python service's clients are a package, which imports each module
    // when first used; a Rust service's a module, declaring each; a
    // TypeScript service's a module, re-exporting each. A Go package is each
    // client's own.
    let package = match lang {
        ServiceLang::Python => Some(encore_clientgen::python_package_init(
            &surface.service,
            &modules,
        )),
        ServiceLang::Rust => Some(encore_clientgen::rust_package_mod(
            &surface.service,
            &modules,
        )),
        ServiceLang::TypeScript => Some(encore_clientgen::typescript_package_index(
            &surface.service,
            &modules,
        )),
        ServiceLang::Go => None,
    };
    if let Some(package) = package {
        if let Some(prev) = file_entries.get(&package.path) {
            problems.add(
                format!(
                    "cannot generate a {} client for service {:?}: {prev} is named \
                     like the package's own {}; give it another \"name\"",
                    clientgen_lang(lang),
                    surface.service,
                    package.path,
                ),
                anchor,
            );
            return None;
        }
        files.push(package);
    }
    Some(Arc::new(Client {
        target: surface.service.clone(),
        files,
        shared,
    }))
}

/// What declares `spec`, for a message: its `api` entry, unless it is the
/// service's code.
fn entry_of(spec: &ir::ClientSpec) -> String {
    match spec.framework {
        true => "its API Framework endpoints".to_string(),
        false => format!("\"api\".\"specs\"[{}]", spec.spec_index),
    }
}

fn graphql_documents(spec: &ir::ClientSpec) -> Vec<encore_clientgen::GraphQlDocument<'_>> {
    spec.graphql_documents
        .iter()
        .map(|d| encore_clientgen::GraphQlDocument {
            path: &d.path,
            source: &d.source,
        })
        .collect()
}

fn gateway_key(gateway: &GatewaySurface, system_test: bool) -> [u8; 32] {
    cache_key(|h| {
        "gateway".hash(h);
        gateway.gateway.hash(h);
        system_test.hash(h);
        gateway.services.len().hash(h);
        for service in &gateway.services {
            service.surface.hash(h);
        }
    })
}

/// The input generation takes for `spec`, and its kind. `None` for what a
/// surface leaves out.
fn spec_input<'a>(
    spec: &'a ir::ClientSpec,
    graphql_docs: &'a [encore_clientgen::GraphQlDocument<'a>],
) -> Option<(SpecInput<'a>, SpecKind)> {
    let input = match &spec.content {
        ir::SpecContent::OpenApi { json, .. } if spec.framework => SpecInput::Encore { json },
        ir::SpecContent::OpenApi { json, .. } => SpecInput::OpenApi { json },
        ir::SpecContent::GraphQl { sdl, .. } => SpecInput::GraphQl {
            sdl,
            path: spec.graphql_path.as_deref().unwrap_or("/graphql"),
            documents: graphql_docs,
        },
        ir::SpecContent::Grpc {
            descriptor_set,
            services,
            ..
        } => SpecInput::Grpc {
            descriptor_set,
            services,
        },
        ir::SpecContent::Encore(_) => return None,
    };
    let kind = input.kind();
    Some((input, kind))
}

pub(super) fn clientgen_lang(lang: ServiceLang) -> encore_clientgen::Lang {
    match lang {
        ServiceLang::TypeScript => encore_clientgen::Lang::TypeScript,
        ServiceLang::Go => encore_clientgen::Lang::Go,
        ServiceLang::Rust => encore_clientgen::Lang::Rust,
        ServiceLang::Python => encore_clientgen::Lang::Python,
    }
}

/// The versions of the generators, which with a client's surface determine
/// its files: this Encore's own (`encore_clientgen` is built with it), and
/// each protoc plugin's it pins.
pub fn generator_versions() -> &'static str {
    static VERSIONS: OnceLock<String> = OnceLock::new();
    VERSIONS.get_or_init(|| {
        let manifest = encore_lib::components::Manifest::current();
        let mut versions = vec![format!("encore {}", crate::version::VERSION.as_str())];
        for plugin in encore_clientgen::plugin::Plugin::ALL {
            if let Some(entry) = manifest.get(plugin.component()) {
                versions.push(format!("{} {}", plugin.component(), entry.version));
            }
        }
        versions.join(", ")
    })
}

/// A cache key: SHA-256 over what `write` hashes and the generators'
/// versions.
fn cache_key(write: impl FnOnce(&mut ShaHasher)) -> [u8; 32] {
    let mut h = ShaHasher(Sha256::new());
    generator_versions().hash(&mut h);
    write(&mut h);
    h.0.finalize().into()
}

/// The cache key of a client of `surface` in `lang`, for a consumer whose
/// `encore_gen` is imported from `go_gen`.
fn client_key(lang: ServiceLang, go_gen: Option<&str>, surface: &ir::ClientSurface) -> [u8; 32] {
    cache_key(|h| {
        "client".hash(h);
        lang.hash(h);
        go_gen.hash(h);
        surface.hash(h);
    })
}

/// A [`Hasher`] feeding SHA-256, for keys a 64-bit hash could collide on.
struct ShaHasher(Sha256);

impl Hasher for ShaHasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    fn finish(&self) -> u64 {
        let digest = self.0.clone().finalize();
        u64::from_le_bytes(digest[..8].try_into().expect("8 bytes"))
    }
}

/// The clients generated lately, by [`cache_key`]: what one of the
/// daemon's checkouts generated for one surface, another, or the next
/// parse, takes as it is.
#[derive(Default)]
struct Cache {
    clients: Lru<Option<Arc<Client>>>,
    gateways: Lru<Arc<Vec<GeneratedFile>>>,
}

impl Cache {
    fn prune(&mut self) {
        self.clients.prune();
        self.gateways.prune();
    }
}

/// How many entries of each kind the cache keeps, the least recently used
/// going first: enough for the consumers of several apps' checkouts.
const CACHE_ENTRIES: usize = 512;

struct Lru<T> {
    entries: HashMap<[u8; 32], (u64, T)>,
    clock: u64,
}

impl<T> Default for Lru<T> {
    fn default() -> Self {
        Lru {
            entries: HashMap::new(),
            clock: 0,
        }
    }
}

impl<T: Clone> Lru<T> {
    fn get(&mut self, key: &[u8; 32]) -> Option<T> {
        self.clock += 1;
        let clock = self.clock;
        self.entries.get_mut(key).map(|(used, value)| {
            *used = clock;
            value.clone()
        })
    }

    fn insert(&mut self, key: [u8; 32], value: T) {
        self.clock += 1;
        self.entries.insert(key, (self.clock, value));
    }

    fn prune(&mut self) {
        if self.entries.len() <= CACHE_ENTRIES {
            return;
        }
        let mut used: Vec<u64> = self.entries.values().map(|(u, _)| *u).collect();
        used.sort_unstable();
        let cutoff = used[used.len() - CACHE_ENTRIES];
        self.entries.retain(|_, (u, _)| *u >= cutoff);
    }
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// The daemon's [`PluginsFor`]: the plugin components, installed when
/// first needed ([`super::plugins::ComponentPlugins`]).
pub struct Components;

impl PluginsFor for Components {
    fn plugins(&self, root: &Path, lang: ServiceLang) -> Box<dyn Plugins> {
        Box::new(super::plugins::ComponentPlugins::new(
            PathBuf::from(root),
            lang,
            crate::components::Installer::global(),
        ))
    }
}

#[cfg(test)]
mod tests;
