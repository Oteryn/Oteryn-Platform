use super::*;
use axum::{
    Extension,
    routing::{get, post},
};
use oteryn_internal_api::guard::{self, Binding, IdentityMap, JsonRule, RoutePolicy};
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    PublicKeyData,
};
use std::collections::HashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const PEER: &str = "game-peer.oteryn.internal";

pub(crate) struct Authority {
    issuer: CertifiedIssuer<'static, KeyPair>,
}
impl Authority {
    fn new() -> Result<Self, rcgen::Error> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(Vec::<String>::new())?;
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        Ok(Self {
            issuer: CertifiedIssuer::self_signed(params, key)?,
        })
    }
    pub(crate) fn issue(
        &self,
        names: &[&str],
        usage: ExtendedKeyUsagePurpose,
    ) -> Result<(String, String), rcgen::Error> {
        let key = KeyPair::generate()?;
        let mut params =
            CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())?;
        params.extended_key_usages = vec![usage];
        let cert = params.signed_by(&key, &self.issuer)?;
        Ok((cert.pem(), key.serialize_pem()))
    }
    /// Client certificate with exactly the given DNS SAN and subject CN (or none).
    fn issue_agent(&self, san: &str, cn: Option<&str>) -> Result<(String, String), rcgen::Error> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec![san.to_owned()])?;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.distinguished_name = rcgen::DistinguishedName::new();
        if let Some(cn) = cn {
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, cn);
        }
        let cert = params.signed_by(&key, &self.issuer)?;
        Ok((cert.pem(), key.serialize_pem()))
    }
}

fn lookup(values: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = values
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |key| map.get(key).cloned()
}

#[test]
fn config_is_all_or_nothing() -> TestResult {
    assert_eq!(Config::from_lookup(lookup(&[]))?, None);
    assert_eq!(
        Config::from_lookup(lookup(&[("OTERYN_INTERNAL_TLS_BIND", "  ")]))?,
        None
    );
    assert!(
        Config::from_lookup(lookup(&[("OTERYN_INTERNAL_TLS_BIND", "127.0.0.1:8543")])).is_err()
    );
    let full = [
        ("OTERYN_INTERNAL_TLS_BIND", "0.0.0.0:8543"),
        ("OTERYN_INTERNAL_TLS_CERT_FILE", "/run/tls/cert.pem"),
        ("OTERYN_INTERNAL_TLS_KEY_FILE", "/run/tls/key.pem"),
        ("OTERYN_INTERNAL_TLS_CLIENT_CA_FILE", "/run/tls/ca.pem"),
    ];
    let config = Config::from_lookup(lookup(&full))?.ok_or("expected config")?;
    assert_eq!(config.bind, "0.0.0.0:8543".parse()?);
    assert_eq!(config.client_ca_file, PathBuf::from("/run/tls/ca.pem"));
    let mut bad = full;
    bad[0].1 = "not-an-address";
    assert!(Config::from_lookup(lookup(&bad)).is_err());
    Ok(())
}

#[test]
fn identity_requires_exactly_one_dns_name() -> TestResult {
    let ca = Authority::new()?;
    let der = |pem: &str| -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        Ok(CertificateDer::from_pem_slice(pem.as_bytes())?.to_vec())
    };
    let (one, _) = ca.issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    assert!(identity(&der(&one)?).is_some());
    let (two, _) = ca.issue(
        &[PEER, "other.oteryn.internal"],
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;
    assert!(identity(&der(&two)?).is_none());
    let (none, _) = ca.issue(&[], ExtendedKeyUsagePurpose::ClientAuth)?;
    assert!(identity(&der(&none)?).is_none());
    assert!(identity(b"not a certificate").is_none());
    Ok(())
}

/// A real guarded route, as module crates mount them, plus a public page.
fn app() -> Result<Router, guard::ConfigError> {
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: Identity::san(PEER)?,
        group: "test".into(),
    }])?);
    let guarded = guard::protect(
        Router::new()
            .route("/internal/v1/test", post(|| async { "accepted" }))
            .route("/internal/v2/test", post(|| async { "accepted v2" })),
        identities,
        RoutePolicy {
            enabled: true,
            group: "test".into(),
            max_body_bytes: 1024,
            max_json_depth: 4,
            json: JsonRule::Object,
        },
    );
    Ok(guarded
        .route(
            "/internal/v1/peer",
            get(
                |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                 client: Option<Extension<VerifiedClient>>| async move {
                    format!("{} {}", peer.ip(), client.is_some())
                },
            ),
        )
        .route("/pl/", get(|| async { "public" }))
        .route("/internal/v3/test", post(|| async { "never" }))
        .route("/internal/test", post(|| async { "never" }))
        .route("/internalv2/test", post(|| async { "never" })))
}

pub(crate) struct Fixture {
    _dir: tempfile::TempDir,
    addr: SocketAddr,
    ca_pem: String,
    pub(crate) ca: Authority,
    server: tokio::task::JoinHandle<()>,
    stop: tokio::sync::watch::Sender<()>,
}

async fn listener() -> Result<Fixture, Box<dyn std::error::Error>> {
    listener_with(app()?, None).await
}

fn write_tls_config(
    dir: &std::path::Path,
    ca: &Authority,
) -> Result<Config, Box<dyn std::error::Error>> {
    let (cert, key) = ca.issue(&["localhost"], ExtendedKeyUsagePurpose::ServerAuth)?;
    let write = |name: &str, body: &str| -> std::io::Result<PathBuf> {
        let path = dir.join(name);
        std::fs::write(&path, body)?;
        Ok(path)
    };
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let key_file = dir.join("key.pem");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&key_file)?
        .write_all(key.as_bytes())?;
    let ca_pem = ca.issuer.pem();
    Ok(Config {
        bind: "127.0.0.1:0".parse()?,
        cert_file: write("cert.pem", &cert)?,
        key_file,
        client_ca_file: write("ca.pem", &ca_pem)?,
    })
}

#[test]
fn tls_credential_configuration() -> TestResult {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir()?;
    let mut config = write_tls_config(dir.path(), &Authority::new()?)?;
    assert!(config.server_config().is_ok());
    fs::set_permissions(&config.key_file, fs::Permissions::from_mode(0o640))?;
    config.cert_file = config.key_file.clone();
    let error = config
        .server_config()
        .err()
        .ok_or("mode was admitted")?
        .to_string();
    assert!(error.contains("OTERYN_INTERNAL_TLS_KEY_FILE"));
    assert!(!error.contains(&config.key_file.display().to_string()));
    Ok(())
}

pub(crate) async fn listener_with(
    app: Router,
    agents: Option<Arc<AgentIdentities>>,
) -> Result<Fixture, Box<dyn std::error::Error>> {
    listener_with_ingress(app, agents, Authority::new()?, GameIngress::default()).await
}

async fn listener_with_ingress(
    app: Router,
    agents: Option<Arc<AgentIdentities>>,
    ca: Authority,
    game: GameIngress,
) -> Result<Fixture, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let config = write_tls_config(dir.path(), &ca)?;
    let ca_pem = ca.issuer.pem();
    let tls = config.server_config()?;
    let socket = tokio::net::TcpListener::bind(config.bind).await?;
    let addr = socket.local_addr()?;
    let (stop, receiver) = tokio::sync::watch::channel(());
    let server = tokio::spawn(serve_until(socket, tls, app, agents, game, receiver));
    Ok(Fixture {
        _dir: dir,
        addr,
        ca_pem,
        ca,
        server,
        stop,
    })
}

/// Raw HTTP/1.1 over TLS 1.3; `None` when the handshake or exchange is refused.
pub(crate) async fn call(
    fixture: &Fixture,
    client: Option<(&str, &str)>,
    request: &str,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(fixture.ca_pem.as_bytes()) {
        roots.add(cert?)?;
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots);
    let mut config = match client {
        Some((cert, key)) => builder.with_client_auth_cert(
            CertificateDer::pem_slice_iter(cert.as_bytes()).collect::<Result<Vec<_>, _>>()?,
            PrivateKeyDer::from_pem_slice(key.as_bytes())?,
        )?,
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(fixture.addr).await?;
    let name = rustls::pki_types::ServerName::try_from("localhost")?;
    let Ok(mut tls) = connector.connect(name, tcp).await else {
        return Ok(None);
    };
    if tls.write_all(request.as_bytes()).await.is_err() {
        return Ok(None);
    }
    let mut response = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), tls.read_to_end(&mut response)).await?;
    if read.is_err() || response.is_empty() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(response)?))
}

const POST: &str = "POST /internal/v1/test HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

fn status(response: &Option<String>) -> Option<&str> {
    response.as_deref()?.split(' ').nth(1)
}

#[tokio::test]
async fn bound_client_certificate_reaches_guarded_route() -> TestResult {
    let fixture = listener().await?;
    let (cert, key) = fixture
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let response = call(&fixture, Some((&cert, &key)), POST).await?;
    assert_eq!(status(&response), Some("200"));
    assert!(response.as_deref().is_some_and(|r| r.ends_with("accepted")));
    let peer = call(
        &fixture,
        Some((&cert, &key)),
        "GET /internal/v1/peer HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert!(
        peer.as_deref()
            .is_some_and(|r| r.ends_with("127.0.0.1 true"))
    );
    Ok(())
}

#[tokio::test]
async fn unbound_or_unverified_clients_are_refused() -> TestResult {
    let fixture = listener().await?;
    // Valid chain, identity not bound to the route's group.
    let (other, other_key) = fixture.ca.issue(
        &["other.oteryn.internal"],
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;
    let response = call(&fixture, Some((&other, &other_key)), POST).await?;
    assert_eq!(status(&response), Some("401"));
    // Ambiguous identity: two DNS names, connection is dropped.
    let (two, two_key) = fixture.ca.issue(
        &[PEER, "other.oteryn.internal"],
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;
    assert_eq!(call(&fixture, Some((&two, &two_key)), POST).await?, None);
    // Same name, foreign CA: handshake refused.
    let rogue = Authority::new()?;
    let (forged, forged_key) = rogue.issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    assert_eq!(
        call(&fixture, Some((&forged, &forged_key)), POST).await?,
        None
    );
    // No client certificate at all.
    assert_eq!(call(&fixture, None, POST).await?, None);
    Ok(())
}

#[tokio::test]
async fn only_internal_paths_are_served() -> TestResult {
    let fixture = listener().await?;
    let (cert, key) = fixture
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let response = call(
        &fixture,
        Some((&cert, &key)),
        "GET /pl/ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await?;
    assert_eq!(status(&response), Some("404"));
    Ok(())
}

#[tokio::test]
async fn public_listener_never_verifies_a_client() -> TestResult {
    use tower::ServiceExt;
    // The same router without this adapter: the guard refuses, whatever the headers say.
    let request = axum::http::Request::post("/internal/v1/test")
        .header("content-type", "application/json")
        .header("x-client-cert-san", PEER)
        .header("x-ssl-client-verify", "SUCCESS")
        .body(axum::body::Body::from("{}"))?;
    let response = app()?.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn v2_prefix_is_served_and_other_prefixes_are_refused() -> TestResult {
    let fixture = listener().await?;
    let (cert, key) = fixture
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let v2 = POST.replace("/internal/v1/test", "/internal/v2/test");
    let response = call(&fixture, Some((&cert, &key)), &v2).await?;
    assert_eq!(status(&response), Some("200"));
    assert!(
        response
            .as_deref()
            .is_some_and(|r| r.ends_with("accepted v2"))
    );
    // The v2 prefix keeps the identity rules: an unbound identity is refused.
    let (other, other_key) = fixture.ca.issue(
        &["other.oteryn.internal"],
        ExtendedKeyUsagePurpose::ClientAuth,
    )?;
    let response = call(&fixture, Some((&other, &other_key)), &v2).await?;
    assert_eq!(status(&response), Some("401"));
    // Routes outside both prefixes exist on the router but stay 404 here.
    for path in ["/internal/v3/test", "/internal/test", "/internalv2/test"] {
        let request = POST.replace("/internal/v1/test", path);
        let response = call(&fixture, Some((&cert, &key)), &request).await?;
        assert_eq!(status(&response), Some("404"), "{path}");
    }
    Ok(())
}

const AGENT_SAN: &str = "agent-a.oteryn.internal";
const AGENT_CN: &str = "oteryn-admin-agent/agent-a";

fn agent_bindings() -> Result<Vec<oteryn_admin::control_http::AgentBinding>, guard::ConfigError> {
    Ok(vec![oteryn_admin::control_http::AgentBinding {
        allowed_worlds: vec!["world-a".into()],
        allowed_nodes: vec![],
        agent_id: "agent-a".into(),
        identity: Identity::san(AGENT_SAN)?,
        result_key: None,
    }])
}

/// The real admin-control router (enabled) plus a probe that reports the agent.
/// The pool is never reached: every request here stops before the database.
fn admin_app() -> Result<Router, Box<dyn std::error::Error>> {
    let pool = oteryn_db::outbox::PgPoolOptions::new()
        .max_connections(2)
        .connect_lazy("postgres://localhost/unused")?;
    let control = oteryn_admin::control_http::router(pool, true, agent_bindings()?)?;
    Ok(control.route(
        "/internal/v1/admin-control/agent-probe",
        get(|agent: Option<Extension<VerifiedAgent>>| async move {
            agent.map_or_else(
                || "agent none".to_owned(),
                |a| format!("agent {}", a.agent_id()),
            )
        }),
    ))
}

fn enabled_agents() -> Result<Option<Arc<AgentIdentities>>, guard::ConfigError> {
    Ok(AgentIdentities::new(true, &agent_bindings()?).map(Arc::new))
}

const PROBE: &str = "GET /internal/v1/admin-control/agent-probe HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";

/// A hello with an unknown member: past dispatch and the identity guard it is
/// refused as invalid input before any database access.
fn hello() -> String {
    let body = r#"{"agent_id":"agent-a","unexpected":true}"#;
    format!(
        "POST /internal/v1/admin-control/hello HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nX-Client-Cert-CN: {AGENT_CN}\r\nX-SSL-Client-S-DN: CN={AGENT_CN}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn agent_of(
    fixture: &Fixture,
    cert: &(String, String),
) -> Result<(Option<String>, Option<String>), Box<dyn std::error::Error>> {
    let client = Some((cert.0.as_str(), cert.1.as_str()));
    let probe = call(fixture, client, PROBE).await?;
    let hello = call(fixture, client, &hello()).await?;
    Ok((probe, hello))
}

#[tokio::test]
async fn admin_agent_with_bound_san_and_cn_is_verified() -> TestResult {
    let fixture = listener_with(admin_app()?, enabled_agents()?).await?;
    let cert = fixture.ca.issue_agent(AGENT_SAN, Some(AGENT_CN))?;
    let (probe, hello) = agent_of(&fixture, &cert).await?;
    assert!(
        probe
            .as_deref()
            .is_some_and(|r| r.ends_with("agent agent-a"))
    );
    assert_eq!(status(&hello), Some("400"));
    assert!(
        hello
            .as_deref()
            .is_some_and(|r| r.contains("ADM_INVALID_PARAMS"))
    );
    Ok(())
}

#[tokio::test]
async fn admin_agent_is_refused_without_a_bound_identity() -> TestResult {
    let fixture = listener_with(admin_app()?, enabled_agents()?).await?;
    let cases = [
        // Wrong SAN for the CN: the CN alone never authenticates.
        ("other.oteryn.internal", Some(AGENT_CN)),
        // Unknown agent id.
        (AGENT_SAN, Some("oteryn-admin-agent/agent-b")),
        // Malformed or missing CN.
        (AGENT_SAN, Some("agent-a")),
        (AGENT_SAN, Some("oteryn-admin-agent/")),
        (AGENT_SAN, Some("oteryn-admin-agent/agent a")),
        (AGENT_SAN, Some("OTERYN-ADMIN-AGENT/agent-a")),
        (AGENT_SAN, None),
    ];
    for (san, cn) in cases {
        let cert = fixture.ca.issue_agent(san, cn)?;
        let (probe, hello) = agent_of(&fixture, &cert).await?;
        assert!(
            probe.as_deref().is_some_and(|r| r.ends_with("agent none")),
            "{san} {cn:?}"
        );
        assert_eq!(status(&hello), Some("403"), "{san} {cn:?}");
        assert!(
            hello
                .as_deref()
                .is_some_and(|r| r.contains("ADM_FORBIDDEN"))
        );
    }
    // Missing client certificate: the handshake is refused.
    assert_eq!(call(&fixture, None, PROBE).await?, None);
    assert_eq!(call(&fixture, None, &hello()).await?, None);
    Ok(())
}

#[tokio::test]
async fn admin_agent_is_never_verified_while_the_flag_is_off() -> TestResult {
    assert!(AgentIdentities::new(false, &agent_bindings()?).is_none());
    let fixture = listener_with(admin_app()?, None).await?;
    let cert = fixture.ca.issue_agent(AGENT_SAN, Some(AGENT_CN))?;
    let (probe, hello) = agent_of(&fixture, &cert).await?;
    assert!(probe.as_deref().is_some_and(|r| r.ends_with("agent none")));
    assert_eq!(status(&hello), Some("403"));
    Ok(())
}

#[tokio::test]
async fn public_listener_never_verifies_an_admin_agent() -> TestResult {
    use tower::ServiceExt;
    let request = axum::http::Request::post("/internal/v1/admin-control/hello")
        .header("content-type", "application/json")
        .header("x-client-cert-cn", AGENT_CN)
        .header("x-client-cert-san", AGENT_SAN)
        .header("x-ssl-client-s-dn", format!("CN={AGENT_CN}"))
        .header("x-ssl-client-verify", "SUCCESS")
        .body(axum::body::Body::from(
            r#"{"agent_id":"agent-a","unexpected":true}"#,
        ))?;
    let response = admin_app()?.oneshot(request).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let probe = axum::http::Request::get("/internal/v1/admin-control/agent-probe")
        .header("x-client-cert-cn", AGENT_CN)
        .body(axum::body::Body::empty())?;
    let body = axum::body::to_bytes(admin_app()?.oneshot(probe).await?.into_body(), 1024).await?;
    assert_eq!(&body[..], b"agent none");
    Ok(())
}

#[tokio::test]
async fn spki_bound_admin_agent_requires_the_pinned_leaf_and_cn() -> TestResult {
    use sha2::{Digest, Sha256};

    let key = KeyPair::generate()?;
    let other_key = KeyPair::generate()?;
    let pin = Identity::spki_sha256(Sha256::digest(key.subject_public_key_info()).into());
    let bindings = [
        ("agent-a", pin.clone()),
        (
            "agent-b",
            Identity::spki_sha256(Sha256::digest(other_key.subject_public_key_info()).into()),
        ),
    ]
    .into_iter()
    .map(
        |(agent_id, identity)| oteryn_admin::control_http::AgentBinding {
            allowed_worlds: vec!["world-a".into()],
            allowed_nodes: vec![],
            agent_id: agent_id.into(),
            identity,
            result_key: None,
        },
    )
    .collect::<Vec<_>>();
    let pool = oteryn_db::outbox::PgPoolOptions::new()
        .max_connections(2)
        .connect_lazy("postgres://localhost/unused")?;
    let control = oteryn_admin::control_http::router(pool, true, bindings.clone())?;
    let other = guard::protect(
        Router::new().route("/internal/v1/test", post(|| async { "accepted" })),
        Arc::new(IdentityMap::new(vec![Binding {
            identity: pin,
            group: "test".into(),
        }])?),
        RoutePolicy {
            enabled: true,
            group: "test".into(),
            max_body_bytes: 1024,
            max_json_depth: 4,
            json: JsonRule::Object,
        },
    );
    let agents = AgentIdentities::new(true, &bindings).map(Arc::new);
    let fixture = listener_with(control.merge(other), agents).await?;
    let issue = |names: Vec<String>, cn: &str, key: &KeyPair| {
        let mut params = CertificateParams::new(names)?;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.distinguished_name = rcgen::DistinguishedName::new();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        Ok::<_, rcgen::Error>(params.signed_by(key, &fixture.ca.issuer)?.pem())
    };

    let key_pem = key.serialize_pem();
    for names in [vec![], vec![AGENT_SAN.into()]] {
        let has_san = !names.is_empty();
        let cert = issue(names, AGENT_CN, &key)?;
        let client = Some((cert.as_str(), key_pem.as_str()));
        let response = call(&fixture, client, &hello()).await?;
        assert_eq!(status(&response), Some("400"));
        assert!(response.is_some_and(|r| r.contains("ADM_INVALID_PARAMS")));

        let response = call(&fixture, client, POST).await?;
        assert_eq!(status(&response), Some(if has_san { "401" } else { "404" }));
    }

    for (cn, signing_key) in [(AGENT_CN, &other_key), ("oteryn-admin-agent/agent-b", &key)] {
        let cert = issue(vec![AGENT_SAN.into()], cn, signing_key)?;
        let signing_key_pem = signing_key.serialize_pem();
        let client = Some((cert.as_str(), signing_key_pem.as_str()));
        let response = call(&fixture, client, &hello()).await?;
        assert_eq!(status(&response), Some("403"));
        assert!(response.is_some_and(|r| r.contains("ADM_FORBIDDEN")));
    }
    Ok(())
}

#[tokio::test]
async fn documented_premium_and_store_certificates_use_dns_san() -> TestResult {
    let mut bindings = Vec::new();
    let mut routes = Router::new();
    let examples = [
        (
            include_str!("../../../../docs/contracts/OTERYN_V2_PREMIUM_TIME_SNAPSHOT_CONTRACT.md"),
            "export PRODUCTS_ENTITLEMENTS_PREMIUM_SNAPSHOT_MTLS_CLIENT_IDENTITY=",
            "premium-reader",
        ),
        (
            include_str!("../../../../docs/contracts/OTERYN_V2_STORE_WIRE_CONTRACT.md"),
            "export PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY=",
            "store-reader",
        ),
    ];
    for (contract, prefix, purpose) in examples {
        let san = contract
            .lines()
            .find_map(|line| line.trim_start().strip_prefix(prefix))
            .ok_or("missing DNS SAN provisioning example")?;
        assert!(contract.contains(&format!("DNS:{san}")));
        bindings.push(Binding {
            identity: Identity::dns_san(san)?,
            group: purpose.into(),
        });
    }
    let identities = Arc::new(IdentityMap::new(bindings)?);
    for (_, _, purpose) in examples {
        routes = routes.merge(guard::protect(
            Router::new().route(
                &format!("/internal/v1/{purpose}"),
                post(|| async { "accepted" }),
            ),
            identities.clone(),
            RoutePolicy {
                enabled: true,
                group: purpose.into(),
                max_body_bytes: 2,
                max_json_depth: 4,
                json: JsonRule::Object,
            },
        ));
    }
    let fixture = listener_with(routes, None).await?;
    for (_, _, purpose) in examples {
        let request = format!(
            "POST /internal/v1/{purpose} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        );
        let (cert, key) = fixture
            .ca
            .issue_agent(&format!("{purpose}.oteryn.internal"), Some("other-cn"))?;
        assert_eq!(
            status(&call(&fixture, Some((&cert, &key)), &request).await?),
            Some("200")
        );
        let (cert, key) = fixture
            .ca
            .issue_agent("unbound.oteryn.internal", Some(purpose))?;
        assert_eq!(
            status(&call(&fixture, Some((&cert, &key)), &request).await?),
            Some("401")
        );
    }
    Ok(())
}

fn lazy_pool() -> Result<sqlx::PgPool, sqlx::Error> {
    sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")
}

async fn mounted_game_app(settings: &[(&str, &str)]) -> Result<Router, Box<dyn std::error::Error>> {
    let pool = lazy_pool()?;
    let values = settings
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
    let app =
        crate::game_routes::Routes::configured(pool, &values, oteryn_core::Environment::Testing)
            .await
            .mount(app()?);
    Ok(app)
}

async fn mounted_game_listener(
    settings: &[(&str, &str)],
) -> Result<Fixture, Box<dyn std::error::Error>> {
    listener_with(mounted_game_app(settings).await?, None).await
}

pub(crate) fn post_request(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn post_invalid(path: &str) -> String {
    post_request(path, "!")
}

fn assert_bazaar_unavailable(response: Option<String>) -> TestResult {
    assert_eq!(status(&response), Some("503"), "{response:?}");
    let (headers, body) = response
        .as_deref()
        .and_then(|response| response.split_once("\r\n\r\n"))
        .ok_or("expected HTTP response")?;
    assert!(
        headers
            .lines()
            .any(|line| line == "cache-control: no-store")
    );
    assert_eq!(body, "");
    Ok(())
}

fn bazaar_ingress(pin: [u8; 32]) -> Result<GameIngress, Box<dyn std::error::Error>> {
    use oteryn_bazaar::game::{
        Authority, AuthorityConfig, PINNED_CONTRACT_SHA256, RecoveryFence,
        authority_http::{BAZAAR_GROUP, router},
    };

    let authority = Authority {
        config: AuthorityConfig {
            enabled: true,
            contract_sha256: Some(PINNED_CONTRACT_SHA256),
            v2_receipts_accepted: true,
            eligibility_and_escrow_accepted: true,
            inbox_and_item_classes_accepted: true,
            gold_fee_and_headroom_accepted: true,
            common_recovery_scope_qualified: true,
            signing_and_retention_accepted: true,
            receipt_authority: "game/receipts".into(),
            projection_authority: "game/bazaar".into(),
            snapshot_keys: vec![(
                "test-key".into(),
                ed25519_dalek::SigningKey::from_bytes(&[42; 32]).verifying_key(),
            )],
            ..AuthorityConfig::default()
        },
        fence: RecoveryFence {
            projection_epoch: 1,
            recovery_generation: 1,
        },
    };
    let identities = Arc::new(IdentityMap::new(vec![Binding {
        identity: Identity::spki_sha256(pin),
        group: BAZAAR_GROUP.into(),
    }])?);
    Ok(GameIngress::bazaar_only(
        router(authority, lazy_pool()?, identities),
        pin,
        [43; 32],
    ))
}

#[tokio::test]
async fn pin_only_bazaar_peer_gets_disabled_fallback() -> TestResult {
    let ca = Authority::new()?;
    let (cert, key) = ca.issue(&[], ExtendedKeyUsagePurpose::ClientAuth)?;
    let client = Some((cert.as_str(), key.as_str()));
    let der = CertificateDer::from_pem_slice(cert.as_bytes())?;
    let leaf = parse_leaf(&der).ok_or("invalid test certificate")?;
    let pin = Sha256::digest(leaf.public_key().raw).into();
    let game = bazaar_ingress(pin)?;
    let app = mounted_game_app(&[]).await?;
    let enabled = listener_with_ingress(app.clone(), None, ca, game).await?;
    let request = post_invalid("/internal/v1/bazaar/commands/pending");
    assert_eq!(
        status(&call(&enabled, client, &request).await?),
        Some("400")
    );
    let (other, other_key) = enabled
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let response = call(&enabled, Some((&other, &other_key)), &request).await?;
    assert_eq!(status(&response), Some("401"));
    assert!(response.is_some_and(|response| response.ends_with("\r\n\r\n")));

    // Repeat with the same CA and leaf after restarting with Bazaar disabled.
    enabled.server.abort();
    let _ = enabled.server.await;
    let fixture = listener_with_ingress(app, None, enabled.ca, GameIngress::default()).await?;
    for suffix in [
        "commands/pending",
        "commands/read",
        "commands/reconcile",
        "transferability",
        "status",
        "watermark",
    ] {
        let request = post_invalid(&format!("/internal/v1/bazaar/{suffix}"));
        assert_bazaar_unavailable(call(&fixture, client, &request).await?)?;
    }
    assert_eq!(call(&fixture, client, POST).await?, None);
    let rogue = Authority::new()?;
    let (cert, key) = rogue.issue(&[], ExtendedKeyUsagePurpose::ClientAuth)?;
    let request = post_invalid("/internal/v1/bazaar/commands/pending");
    assert_eq!(call(&fixture, Some((&cert, &key)), &request).await?, None);
    assert_eq!(call(&fixture, None, &request).await?, None);
    Ok(())
}

#[tokio::test]
async fn store_refuses_missing_and_ambiguous_sans_over_tls() -> TestResult {
    use oteryn_store::{delivery, purchase};

    let store = "store.oteryn.internal";
    for (enabled, expected) in [("true", "401"), ("false", "503")] {
        let fixture = mounted_game_listener(&[
            ("APP_ENV", "testing"),
            ("OTERYN_COINS_V2_WIRE", "true"),
            ("PRODUCTS_ENTITLEMENTS_STORE_DELIVERY_ENABLED", enabled),
            ("PRODUCTS_ENTITLEMENTS_STORE_PURCHASE_ENABLED", enabled),
            (
                "PRODUCTS_ENTITLEMENTS_STORE_SOURCE_AUTHORITY",
                "oteryn-game/store-consumer",
            ),
            ("PRODUCTS_ENTITLEMENTS_STORE_MTLS_CLIENT_IDENTITY", store),
        ])
        .await?;
        for names in [&[][..], &[store, PEER], &[PEER]] {
            let (cert, key) = fixture
                .ca
                .issue(names, ExtendedKeyUsagePurpose::ClientAuth)?;
            for path in [
                delivery::http::PENDING_PATH,
                delivery::http::READ_PATH,
                delivery::http::RECEIPT_PATH,
                delivery::http::RECONCILE_PATH,
                "/internal/v2/products-entitlements/store/operations/pending",
                "/internal/v2/products-entitlements/store/operations/read",
                "/internal/v2/products-entitlements/store/operations/receipt",
                "/internal/v2/products-entitlements/store/operations/reconcile",
                purchase::http::BALANCE_PATH,
                purchase::http::HISTORY_PATH,
                purchase::http::PURCHASE_PATH,
                purchase::http::PURCHASE_V2_PATH,
                purchase::http::INTENT_V2_PATH,
            ] {
                let response = call(&fixture, Some((&cert, &key)), &post_invalid(path)).await?;
                assert_eq!(status(&response), Some(expected), "{path}, {names:?}");
                assert!(response.is_some_and(|response| response.ends_with("\r\n\r\n")));
            }
        }
    }
    Ok(())
}

async fn journal_san_configuration(
    identity: &str,
    flags: &[&str],
    source: (&str, &str),
    paths: &[&str],
) -> TestResult {
    for (enabled, san, expected) in [
        ("true", "urn:oteryn:journal", "503"),
        ("true", "", "503"),
        ("false", PEER, "503"),
        ("true", PEER, "400"),
    ] {
        let mut settings = vec![
            source,
            ("PORTAL_PLAYERDATA_JOURNAL_FAMILIES", "BANK,ITEMS,stamina"),
        ];
        settings.extend(flags.iter().map(|&flag| (flag, enabled)));
        if !san.is_empty() {
            settings.push((identity, san));
        }
        let fixture = mounted_game_listener(&settings).await?;
        for (name, expected) in [
            (PEER, expected),
            (
                "stranger.test",
                if expected == "400" { "401" } else { expected },
            ),
        ] {
            let (cert, key) = fixture
                .ca
                .issue(&[name], ExtendedKeyUsagePurpose::ClientAuth)?;
            for path in paths {
                let response = call(&fixture, Some((&cert, &key)), &post_invalid(path)).await?;
                assert_eq!(
                    status(&response),
                    Some(expected),
                    "{identity}={san:?}, {name}, {path}: {response:?}"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn sessions_routes_require_a_dns_san_binding() -> TestResult {
    use oteryn_playerdata::sessions;
    let mut paths = vec![sessions::RECORDS];
    paths.extend(sessions::COMMANDS);
    journal_san_configuration(
        sessions::IDENTITY,
        &[
            "PORTAL_PLAYERDATA_G9_INGEST_ENABLED",
            "PORTAL_PLAYERDATA_G9_REPLAY_COMMANDS_ENABLED",
        ],
        (
            "PORTAL_PLAYERDATA_G9_SOURCE_AUTHORITY",
            "oteryn-game/sessions",
        ),
        &paths,
    )
    .await
}

#[tokio::test]
async fn items_journal_routes_require_a_dns_san_binding() -> TestResult {
    use oteryn_playerdata::journal;
    journal_san_configuration(
        journal::ITEMS_IDENTITY,
        &[journal::ITEMS_ENABLED],
        (journal::ITEMS_SOURCE, "OTERYN_GAME_JOURNAL"),
        &[
            oteryn_playerdata::sessions::RECORDS,
            "/internal/v1/playerdata/journal/cursor",
        ],
    )
    .await
}

#[tokio::test]
async fn progress_journal_routes_require_a_dns_san_binding() -> TestResult {
    use oteryn_playerdata::journal;
    journal_san_configuration(
        journal::PROGRESS_IDENTITY,
        &[journal::PROGRESS_ENABLED],
        (journal::PROGRESS_SOURCE, "oteryn:journal:primary"),
        &[
            "/internal/v1/playerdata/progress/record",
            "/internal/v1/playerdata/progress/watermark",
        ],
    )
    .await
}

#[tokio::test]
async fn internal_drain_finishes_accepted_work_and_stops_listening() -> TestResult {
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let app = Router::new().route(
        "/internal/v1/test",
        post({
            let started = started.clone();
            let release = release.clone();
            move || async move {
                started.notify_one();
                release.notified().await;
                "accepted"
            }
        }),
    );
    let fixture = listener_with(app, None).await?;
    let (cert, key) = fixture
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let control = async {
        started.notified().await;
        fixture.stop.send(())?;
        while tokio::net::TcpStream::connect(fixture.addr).await.is_ok() {
            tokio::task::yield_now().await;
        }
        release.notify_one();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    let (response, ()) = tokio::time::timeout(oteryn_gateway::SHUTDOWN_DEADLINE, async {
        tokio::try_join!(call(&fixture, Some((&cert, &key)), POST), control)
    })
    .await??;
    assert!(response.is_some_and(|r| r.ends_with("accepted")));
    fixture.server.await?;
    Ok(())
}

/// The Game analytics wire over a real handshake: an accepted page, bad input and a
/// peer of another purpose. It needs its own database, as its schema name is fixed.
#[tokio::test]
async fn postgres_analytics_ingest_answers_over_the_internal_listener() -> TestResult {
    const SAN: &str = "game-admin-analytics";
    const PATH: &str = "/internal/v1/admin-analytics/page";
    const DAY: i64 = 86_400;
    let _database_guard = oteryn_db::test_support::global_lock_guard().await?;
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
        return Ok(());
    };
    let root = sqlx::PgPool::connect(&url).await?;
    let name = format!("analytics_tls_{}", oteryn_core::new_id().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&root)
        .await?;
    let options: sqlx::postgres::PgConnectOptions = url.parse()?;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.database(&name))
        .await?;
    oteryn_db::migrate(&pool).await?;
    sqlx::query(
        "INSERT INTO admin_analytics.fence(authority,epoch,privacy_floor)
         VALUES('test-game',1,'policy-1')",
    )
    .execute(&pool)
    .await?;
    let fixture = listener_with(
        oteryn_admin::analytics::router(
            pool.clone(),
            oteryn_admin::analytics::Config {
                ingest: true,
                present: false,
                authority: "test-game".into(),
                privacy: "policy-1".into(),
                requests_per_minute: 1200,
                max_staging_bytes: 268_435_456,
            },
            Arc::new(IdentityMap::new(vec![Binding {
                identity: Identity::san(SAN)?,
                group: SAN.into(),
            }])?),
        ),
        None,
    )
    .await?;
    // The pinned page, moved to a finished day that is still retained. The wire
    // form fixes the member order, so only the values change.
    let today = i64::try_from(oteryn_admin::analytics::now())? / DAY * DAY;
    let mut page = include_str!(
        "../../../crates/admin/tests/fixtures/admin_analytics/valid/page-creature_kills_daily.json"
    )
    .trim_end()
    .to_owned();
    for (pinned, moved) in [
        (
            r#""bucket_start":"1793664000""#,
            format!(r#""bucket_start":"{}""#, today - 2 * DAY),
        ),
        (
            r#""bucket_end":"1793750400""#,
            format!(r#""bucket_end":"{}""#, today - DAY),
        ),
        (
            r#""source_observed_at":"1793836800""#,
            format!(r#""source_observed_at":"{today}""#),
        ),
    ] {
        assert!(page.contains(pinned), "{pinned}");
        page = page.replace(pinned, &moved);
    }
    let (cert, key) = fixture
        .ca
        .issue(&[SAN], ExtendedKeyUsagePurpose::ClientAuth)?;
    let (other, other_key) = fixture
        .ca
        .issue(&[PEER], ExtendedKeyUsagePurpose::ClientAuth)?;
    let stored = "SELECT count(*) FROM admin_analytics.pages";
    for (client, body, expected, pages) in [
        ((&other, &other_key), page.as_str(), "401", 0_i64),
        ((&cert, &key), "{}", "400", 0),
        ((&cert, &key), page.as_str(), "200", 1),
    ] {
        let response = call(
            &fixture,
            Some((client.0, client.1)),
            &post_request(PATH, body),
        )
        .await?;
        assert_eq!(status(&response), Some(expected));
        let count: i64 = sqlx::query_scalar(stored).fetch_one(&pool).await?;
        assert_eq!(count, pages, "after {expected}");
    }
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&root)
    .await?;
    root.close().await;
    Ok(())
}
