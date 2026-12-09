//! The signing service's server: the supervisor's, which holds the keys.
//!
//! It is built from the supervisor's own gateway slice: the deployment's auth
//! methods, which calls from other containers are verified with; service
//! discovery, with each service's method, which calls to it are signed with;
//! the gateways, whose routes say which services each exposes; and the
//! platform's keys, which requests from the platform are verified with. And from
//! [`Clients`], the gateway programs the supervisor has started, by process
//! id, which it keeps up to date as it starts and reaps them.
//!
//! ## The socket
//!
//! As a process's push socket (build ADR 0006): the caller supplies a path in
//! a fresh directory only the container's user can reach (`0700`); the
//! server binds it, replacing a socket an earlier run left there and
//! refusing to replace anything else, makes it `0600`, and removes it once it
//! stops serving. Its permissions keep out other users; the peer check below
//! keeps out the container's other processes.
//!
//! ## Who may call
//!
//! A call is answered only for a registered gateway program, or a descendant
//! of one, as the kernel names the connection's peer ([`crate::peer`]); any
//! other is refused with `PERMISSION_DENIED`. The connection is not closed:
//! the refusal says why, where a closed connection would not. A connection
//! is matched to its program once, and the program checked to be registered
//! still on every call, so a program [`Clients::unregister`]ed is refused at
//! once on connections it left behind.

// A call is answered with tonic's Status, unboxed, as its handlers return it.
#![allow(clippy::result_large_err)]

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use encore_os::ipc::UnixListener;
use encore_reqauth::meta::{MetaKey, MetaMapMut};
use encore_reqauth::platform;
use encore_reqauth::svcauth;
use encore_runtimecfg::pb;
use encore_runtimecfg::signing::call_signing_server::{CallSigning, CallSigningServer};
use encore_runtimecfg::signing::sign_request::Origin;
use encore_runtimecfg::signing::verify_response::Verdict as WireVerdict;
use encore_runtimecfg::signing::{
    SignRequest, SignResponse, VerifyPlatformRequest, VerifyPlatformResponse, VerifyRequest,
    VerifyResponse,
};
use tonic::{Request, Response, Status};

use crate::metadata;
use crate::methods::{self, Method};
use crate::peer::{Peer, PeerStream};
use crate::{Verdict, gateway_caller};

/// A gateway program, as the supervisor started it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    /// The gateway it serves, by its name or rid in the runtime config. A
    /// request it forwards is signed only for a service on this gateway's
    /// routes.
    pub gateway: String,
    /// The service hosting the gateway (parser ADR 0008): the caller its own
    /// calls name.
    pub service: String,
}

/// The gateway programs allowed to call, by process id. Shared between the
/// supervisor, which registers each program as it starts it and unregisters
/// it as it reaps it, and the server, which reads it on every call.
///
/// A program's process id is unregistered no later than it is reaped, so it
/// cannot be taken by another process while it is registered.
#[derive(Debug, Clone, Default)]
pub struct Clients {
    by_pid: Arc<RwLock<HashMap<u32, Arc<Client>>>>,
}

impl Clients {
    pub fn new() -> Clients {
        Clients::default()
    }

    /// Allows the process `pid`, and its descendants, to call as `client`,
    /// replacing whatever `pid` was registered as.
    pub fn register(&self, pid: u32, client: Client) {
        self.by_pid
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pid, Arc::new(client));
    }

    /// Disallows the process `pid`, on the connections it, or a descendant,
    /// already has too. Returns what it was registered as.
    pub fn unregister(&self, pid: u32) -> Option<Client> {
        self.by_pid
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&pid)
            .map(Arc::unwrap_or_clone)
    }

    /// What the process `pid` is registered as, if it is.
    pub fn get(&self, pid: u32) -> Option<Arc<Client>> {
        self.by_pid
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&pid)
            .cloned()
    }
}

/// The signing service, ready to serve.
#[derive(Clone)]
pub struct SigningServer {
    tables: Arc<Tables>,
    clients: Clients,
}

/// What the server signs and verifies by, built once.
struct Tables {
    /// The methods a call from another container is verified with: the
    /// deployment's auth methods.
    inbound: Vec<Method>,
    /// How a call to each service in service discovery is signed: the first
    /// method its entry lists, or `noop` for none, as the supervisor signs
    /// its services' calls. `None` for a method that cannot be used.
    signers: HashMap<String, Option<Method>>,
    /// The services each gateway's routes name, by the gateway's name and by
    /// its rid.
    exposed: HashMap<String, Arc<BTreeSet<String>>>,
    /// The keys requests from the platform are verified with. None refuses
    /// every such request.
    platform: Vec<svcauth::EncoreAuthKey>,
}

impl SigningServer {
    /// Builds the server from the supervisor's gateway slice, for the
    /// gateway programs in `clients`. Returns it with warnings about
    /// configuration it could make no use of: an unusable signing key, or
    /// platform key.
    pub fn new(cfg: &pb::RuntimeConfig, clients: Clients) -> (SigningServer, Vec<String>) {
        let mut warnings = Vec::new();
        let env = cfg.environment.clone().unwrap_or_default();
        let deployment = cfg.deployment.clone().unwrap_or_default();

        let mut signers = HashMap::new();
        for (name, location) in deployment
            .service_discovery
            .iter()
            .flat_map(|d| &d.services)
        {
            let mut problems = Vec::new();
            let signer = match location.auth_methods.first() {
                None => Some(Arc::new(encore_reqauth::svcauth::Noop) as Method),
                Some(method) => methods::method(&env, method, &mut problems),
            };
            warnings.extend(
                problems
                    .into_iter()
                    .map(|p| format!("service {name:?}: {p}")),
            );
            signers.insert(name.clone(), signer);
        }

        let mut problems = Vec::new();
        let inbound = deployment
            .auth_methods
            .iter()
            .filter_map(|method| methods::method(&env, method, &mut problems))
            .collect();
        warnings.extend(problems.into_iter().map(|p| format!("inbound auth: {p}")));

        let mut exposed = HashMap::new();
        let gateways = cfg
            .infra
            .as_ref()
            .and_then(|infra| infra.resources.as_ref())
            .map(|resources| resources.gateways.as_slice())
            .unwrap_or_default();
        for gateway in gateways {
            let services: Arc<BTreeSet<String>> = Arc::new(
                gateway
                    .routes
                    .iter()
                    .map(|route| route.service.clone())
                    .collect(),
            );
            for key in [&gateway.encore_name, &gateway.rid] {
                if !key.is_empty() {
                    exposed.insert(key.clone(), Arc::clone(&services));
                }
            }
        }

        let platform = methods::platform_keys(cfg, &mut warnings);

        let tables = Tables {
            inbound,
            signers,
            exposed,
            platform,
        };
        let server = SigningServer {
            tables: Arc::new(tables),
            clients,
        };
        (server, warnings)
    }

    /// Listens at `path`, replacing a socket an earlier run left there.
    /// Returns what serves it until `shutdown` completes, then waits for the
    /// calls in flight and removes the socket.
    ///
    /// Binds before returning, so the socket is there once this returns, for
    /// the programs started after; must be called on a Tokio runtime.
    pub fn bind(
        self,
        path: PathBuf,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> io::Result<impl Future<Output = Result<(), tonic::transport::Error>> + Send + 'static>
    {
        let listener = UnixListener::bind_private(&path)?;
        let incoming = futures_util::stream::poll_fn(move |cx| {
            listener
                .poll_accept(cx)
                .map(|result| Some(result.map(PeerStream::new)))
        });
        Ok(async move {
            let served = tonic::transport::Server::builder()
                .add_service(CallSigningServer::new(self))
                .serve_with_incoming_shutdown(incoming, shutdown)
                .await;
            let _ = std::fs::remove_file(&path);
            served
        })
    }

    /// The gateway program a call is from.
    fn client<T>(&self, request: &Request<T>) -> Result<Arc<Client>, Status> {
        let Some(peer) = request.extensions().get::<Arc<Peer>>() else {
            return Err(Status::permission_denied(
                "the call's connection has no peer to identify",
            ));
        };
        peer.client(&self.clients).map_err(|reason| {
            tracing::warn!("refused a call to the signing service: {reason}");
            Status::permission_denied(reason)
        })
    }

    fn sign_for(&self, client: &Client, req: SignRequest) -> Result<SignResponse, Status> {
        let origin = Origin::try_from(req.origin).unwrap_or(Origin::Unspecified);
        let service = req.service;
        if service.is_empty() {
            return Err(Status::invalid_argument("the call names no service"));
        }
        match origin {
            Origin::Unspecified => {
                return Err(Status::invalid_argument(
                    "the call is neither forwarded nor the gateway's own",
                ));
            }
            Origin::Forwarded => {
                let routed = self
                    .tables
                    .exposed
                    .get(&client.gateway)
                    .is_some_and(|services| services.contains(&service));
                if !routed {
                    return Err(Status::permission_denied(format!(
                        "gateway {:?} has no route to service {service:?}, so forwards no \
                         request to it",
                        client.gateway
                    )));
                }
            }
            Origin::Own => {}
        }
        let signer = match self.tables.signers.get(&service) {
            None => {
                return Err(Status::not_found(format!(
                    "service discovery has no service {service:?}"
                )));
            }
            Some(None) => {
                return Err(Status::failed_precondition(format!(
                    "calls to service {service:?} cannot be signed: its auth method has no \
                     usable keys"
                )));
            }
            Some(Some(signer)) => signer,
        };

        // The caller and the service are this server's to set, and any
        // signature the call carried is replaced.
        let mut call = metadata::from_wire(req.metadata, |name| {
            metadata::is_signed(name)
                && name != MetaKey::Caller.header_key()
                && name != MetaKey::Service.header_key()
        })
        .map_err(Status::invalid_argument)?;
        let set = |call: &mut http::HeaderMap, key, value: String| {
            call.set(key, value)
                .map_err(|err| Status::invalid_argument(format!("{}: {err:#}", key.header_key())))
        };
        set(&mut call, MetaKey::Service, service.clone())?;
        if origin == Origin::Own {
            set(&mut call, MetaKey::Caller, gateway_caller(&client.service))?;
        }
        methods::sign(signer.as_ref(), &mut call, SystemTime::now()).map_err(Status::internal)?;

        Ok(SignResponse {
            metadata: metadata::to_wire(&call, metadata::is_metadata),
        })
    }

    fn verify_call(&self, req: VerifyRequest) -> Result<VerifyResponse, Status> {
        let call = metadata::from_wire(req.metadata, metadata::is_metadata)
            .map_err(Status::invalid_argument)?;
        let (verdict, reason) =
            match methods::verify(&self.tables.inbound, &call, SystemTime::now()) {
                Verdict::Verified => (WireVerdict::Verified, String::new()),
                Verdict::Unsigned => (WireVerdict::Unsigned, String::new()),
                Verdict::Refused(reason) => (WireVerdict::Refused, reason),
            };
        Ok(VerifyResponse {
            verdict: verdict as i32,
            reason,
        })
    }

    fn verify_platform_request(&self, req: VerifyPlatformRequest) -> VerifyPlatformResponse {
        let signed = platform::Signed {
            date: &req.date,
            method: &req.method,
            service: Some(req.service.as_str()).filter(|s| !s.is_empty()),
            path: &req.path,
            query: Some(req.query.as_str()).filter(|q| !q.is_empty()),
        };
        let refusal =
            methods::verify_platform(&self.tables.platform, &req.mac, &signed, SystemTime::now())
                .err();
        VerifyPlatformResponse {
            verified: refusal.is_none(),
            reason: refusal.unwrap_or_default(),
        }
    }
}

#[tonic::async_trait]
impl CallSigning for SigningServer {
    async fn sign(&self, request: Request<SignRequest>) -> Result<Response<SignResponse>, Status> {
        let client = self.client(&request)?;
        self.sign_for(&client, request.into_inner())
            .map(Response::new)
    }

    async fn verify(
        &self,
        request: Request<VerifyRequest>,
    ) -> Result<Response<VerifyResponse>, Status> {
        self.client(&request)?;
        self.verify_call(request.into_inner()).map(Response::new)
    }

    async fn verify_platform(
        &self,
        request: Request<VerifyPlatformRequest>,
    ) -> Result<Response<VerifyPlatformResponse>, Status> {
        self.client(&request)?;
        Ok(Response::new(
            self.verify_platform_request(request.into_inner()),
        ))
    }
}
