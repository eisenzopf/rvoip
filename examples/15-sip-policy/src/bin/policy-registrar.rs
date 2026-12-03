use std::collections::HashMap;
use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rvoip_sip::{
    Config, DigestAuth, DigestAuthenticator, MediaMode, SipDigestPolicyBindings,
    SipRegistrationPolicy, SipRegistrationRouteResolver, UnifiedCoordinator,
};
use rvoip_sip_core::builder::SimpleRequestBuilder;
use rvoip_sip_core::types::headers::{HeaderAccess, HeaderValue};
use rvoip_sip_core::{
    parse_message, HeaderName, Message, Method, Response, StatusCode, TypedHeader,
};
use rvoip_sip_policy::{
    ProvisionedTrunk, ResolvedRoute, RouteAccess, RouteFacts, RouteOperation, RoutePermission,
    VerifiedPrincipal,
};
use rvoip_sip_registrar::{AddressOfRecord, RegistrarError};
use sip_policy_examples::policy_engine;
use tokio::net::UdpSocket;
use tokio::time::{sleep, timeout};

const REALM: &str = "registrar.example.invalid";
const ISSUER: &str = "example-provisioning";
const TENANT: &str = "example-tenant";
const ACCOUNT: &str = "alice";
const TRUNK: &str = "branch-office";
const OTHER: &str = "other-account";
const DEADLINE: Duration = Duration::from_secs(3);

struct Routes(Arc<AtomicUsize>);

impl SipRegistrationRouteResolver for Routes {
    fn resolve<'a>(
        &'a self,
        aor: &'a AddressOfRecord,
        principal: Option<VerifiedPrincipal<'a>>,
    ) -> RouteFacts<'a> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let route = ResolvedRoute::new(
            TENANT,
            aor.as_str(),
            RouteOperation::Register,
            RouteAccess::Protected,
        );
        let expected = VerifiedPrincipal::new(ISSUER, TENANT, TRUNK);
        let permission = principal
            .filter(|principal| {
                *principal == expected && aor.user() == ACCOUNT && aor.domain() == REALM
            })
            .map(|principal| RoutePermission::new(principal, route));
        RouteFacts::new(Some(route), permission)
    }
}

async fn exchange(
    client: &UdpSocket,
    server: SocketAddr,
    account: &str,
    cseq: u32,
    proof: Option<&str>,
) -> Result<Response, Box<dyn Error>> {
    let source = client.local_addr()?;
    let aor = format!("sip:{account}@{REALM}");
    let mut request = SimpleRequestBuilder::new(Method::Register, &format!("sip:{server}"))?
        .call_id(account)
        .cseq(cseq)
        .via_socket_addr(source, "UDP", Some(&format!("z9hG4bK-{account}-{cseq}")))
        .from("Local account", &aor, Some("policy-registrar"))
        .to("Local account", &aor, None)
        .contact(&format!("sip:{account}@{source}"), None)
        .max_forwards(70)
        .expires(60);
    if let Some(proof) = proof {
        request = request.header(TypedHeader::Other(
            HeaderName::Authorization,
            HeaderValue::Raw(proof.as_bytes().to_vec()),
        ));
    }
    client
        .send_to(&Message::Request(request.build()).to_bytes(), server)
        .await?;
    let response = timeout(DEADLINE, async {
        let mut buffer = [0; 4096];
        loop {
            let (len, _) = client.recv_from(&mut buffer).await?;
            if let Message::Response(response) = parse_message(&buffer[..len])? {
                if response.call_id().is_some_and(|id| id.as_str() == account)
                    && response
                        .cseq()
                        .is_some_and(|value| value.sequence() == cseq)
                {
                    return Ok::<_, Box<dyn Error>>(response);
                }
            }
        }
    })
    .await??;
    Ok(response)
}

async fn register(
    client: &UdpSocket,
    server: SocketAddr,
    account: &str,
    password: &str,
) -> Result<StatusCode, Box<dyn Error>> {
    let initial = exchange(client, server, account, 1, None).await?;
    assert_eq!(initial.status(), StatusCode::Unauthorized);
    let header = initial
        .raw_header_value(&HeaderName::WwwAuthenticate)
        .ok_or("missing Digest challenge")?;
    let challenge = DigestAuthenticator::parse_challenge(&header)?;
    let uri = format!("sip:{server}");
    let computed = DigestAuth::compute_response_with_state(
        account, password, &challenge, "REGISTER", &uri, 1, None,
    )?;
    let proof = DigestAuth::format_authorization_with_state(account, &challenge, &uri, &computed);
    Ok(exchange(client, server, account, 2, Some(&proof))
        .await?
        .status())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    let addr = socket.local_addr()?;
    drop(socket);
    let mut config = Config::on("policy-registrar", addr.ip(), addr.port());
    config.media_mode = MediaMode::SignalingOnly { sdp_rtp_port: 9 };
    let coordinator = UnifiedCoordinator::new(config).await?;

    let bindings = SipDigestPolicyBindings::new().with_account(
        REALM,
        ACCOUNT,
        ProvisionedTrunk::new(ISSUER, TENANT, TRUNK)?,
    )?;
    let password = uuid::Uuid::new_v4().to_string();
    let checks = Arc::new(AtomicUsize::new(0));
    let registrar = coordinator
        .start_registration_server_with_policy(
            REALM,
            HashMap::from([
                (ACCOUNT.to_owned(), password.clone()),
                (OTHER.to_owned(), password.clone()),
            ]),
            SipRegistrationPolicy::new(policy_engine()?, bindings, Routes(Arc::clone(&checks))),
        )
        .await?;
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;

    assert_eq!(
        register(&client, addr, ACCOUNT, &password).await?,
        StatusCode::Ok
    );
    let aor = AddressOfRecord::from_user_domain(ACCOUNT, REALM)?;
    let contact = timeout(DEADLINE, async {
        loop {
            if let Ok(mut bindings) = registrar.lookup_aor(&aor).await {
                if let Some(binding) = bindings.pop() {
                    assert!(bindings.is_empty());
                    break binding;
                }
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await?;
    assert_eq!(
        contact.uri,
        format!("sip:{ACCOUNT}@{}", client.local_addr()?)
    );

    assert_eq!(
        register(&client, addr, OTHER, &password).await?,
        StatusCode::Forbidden
    );
    assert!(matches!(
        registrar
            .lookup_aor(&AddressOfRecord::from_user_domain(OTHER, REALM)?)
            .await,
        Err(RegistrarError::UserNotFound(_))
    ));
    assert_eq!(checks.load(Ordering::Relaxed), 2);
    println!("registrar: provisioned account committed one binding, unbound account got 403");

    coordinator.shutdown_gracefully(Some(DEADLINE)).await?;
    Ok(())
}
