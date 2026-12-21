//! CLI-first peer pairing.
//!
//! `intendant peer invite` runs on the daemon that will accept inbound
//! federation connections. It issues a fresh client certificate from that
//! daemon's access CA and packages it with the daemon's Agent Card URL plus
//! server-cert fingerprint.
//!
//! `intendant peer join <invite>` runs on the daemon that will connect out. It
//! stores the peer-issued client identity in the local per-user access cert
//! store and writes/updates a `[[peer]]` block in `intendant.toml`.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::access;
use crate::error::CallerError;
use crate::project::{PeerConfig, Project};

const INVITE_PREFIX: &str = "intendant-peer-v1.";
pub const AGENT_CARD_PATH: &str = "/.well-known/agent-card.json";
const DEFAULT_WEB_PORT: u16 = intendant_core::net::DEFAULT_GATEWAY_PORT;
pub const PEER_CLIENT_AUTH_WARNING: &str =
    "Peer credentials were issued, but this gateway is not accepting mTLS client certificates. Paired peers cannot connect until the daemon uses its default mTLS gateway or enables [server.mtls].";

/// Whether the configured gateway can accept peer-issued client certificates.
/// TLS-only is the one incompatible posture; native mTLS is otherwise the
/// gateway default even when neither section is explicitly enabled.
pub fn configured_peer_client_auth_armed(server: &crate::project::ServerConfig) -> bool {
    server.mtls.enabled || !server.tls.enabled
}

pub fn peer_client_auth_warning(client_auth_armed: bool) -> Option<&'static str> {
    (!client_auth_armed).then_some(PEER_CLIENT_AUTH_WARNING)
}

/// CLI pairing commands run outside the live web-gateway runtime, so they can
/// only inspect persisted config (runtime `--tls` flags are not visible here).
/// Failure to discover a project must never turn successful certificate
/// issuance into a pairing failure.
fn warn_if_configured_gateway_not_client_auth_armed() {
    let Some(warning) = Project::detect().ok().and_then(|project| {
        peer_client_auth_warning(configured_peer_client_auth_armed(&project.config.server))
    }) else {
        return;
    };
    eprintln!(":: WARNING: {warning}");
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerInvite {
    pub version: u8,
    pub card_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_cert_fingerprint: Option<String>,
    /// The issuing daemon's Ed25519 daemon-identity public key
    /// (base64url, unpadded). Version 2 invites carry it so the joining
    /// daemon can verify identity-bound leaf attestations on fleet-name
    /// and relayed dials (rotation-proof; see
    /// `crate::access::identity_attestation`). It rides the invite under
    /// the same out-of-band custody as the `server_cert_fingerprint` pin
    /// (B0 ruling P2) — the ceremony, not any later fetch, is what makes
    /// it trustworthy. Version 1 invites (pre-B2 issuers, or an issuer
    /// whose identity key failed to load) omit it; joiners then keep
    /// legacy raw-pin behavior on every candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_identity_public_key: Option<String>,
    pub client_cert_pem: String,
    pub client_key_pem: String,
    pub issued_at_unix: i64,
}

#[derive(Debug, Clone)]
pub struct InviteOptions {
    pub card_url: Option<String>,
    pub label: Option<String>,
    pub client_name: Option<String>,
    pub profile: Option<String>,
    pub folders: Vec<PathBuf>,
    pub port: u16,
}

impl Default for InviteOptions {
    fn default() -> Self {
        Self {
            card_url: None,
            label: None,
            client_name: None,
            profile: None,
            folders: Vec::new(),
            port: DEFAULT_WEB_PORT,
        }
    }
}

#[derive(Debug)]
pub struct InviteOutcome {
    pub invite: PeerInvite,
    pub encoded: String,
    pub profile: String,
    pub server_cert_fingerprint: String,
}

#[derive(Debug, Default)]
struct PeerArgs {
    action: PeerAction,
    card_url: Option<String>,
    label: Option<String>,
    client_name: Option<String>,
    port: u16,
    invite: Option<String>,
    target_url: Option<String>,
    code_or_id: Option<String>,
    profile: Option<String>,
    folders: Option<Vec<PathBuf>>,
    requester_card_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PeerAction {
    Invite,
    Join,
    Request,
    Requests,
    Approve,
    Deny,
    Complete,
    Identities,
    SetProfile,
    Revoke,
    #[default]
    Help,
}

#[derive(Debug)]
pub struct JoinOutcome {
    pub card_url: String,
    pub config_path: PathBuf,
    pub client_cert_path: PathBuf,
    pub client_key_path: PathBuf,
    pub updated_existing: bool,
}

/// Top-level entry invoked from `main()` when argv[1] == "peer".
pub async fn run(argv: Vec<String>) -> Result<(), CallerError> {
    let args = parse_args(&argv)?;
    match args.action {
        PeerAction::Help => {
            print_help();
            Ok(())
        }
        PeerAction::Invite => cmd_invite(args),
        PeerAction::Join => cmd_join(args),
        PeerAction::Request => cmd_request(args).await,
        PeerAction::Requests => cmd_requests(),
        PeerAction::Approve => cmd_approve(args),
        PeerAction::Deny => cmd_deny(args),
        PeerAction::Complete => cmd_complete(args).await,
        PeerAction::Identities => cmd_identities(),
        PeerAction::SetProfile => cmd_set_profile(args),
        PeerAction::Revoke => cmd_revoke(args),
    }
}

fn parse_args(argv: &[String]) -> Result<PeerArgs, CallerError> {
    let mut args = PeerArgs {
        port: DEFAULT_WEB_PORT,
        ..PeerArgs::default()
    };

    let Some(first) = argv.first() else {
        return Ok(args);
    };

    args.action = match first.as_str() {
        "invite" => PeerAction::Invite,
        "join" => PeerAction::Join,
        "request" => PeerAction::Request,
        "requests" => PeerAction::Requests,
        "approve" => PeerAction::Approve,
        "deny" => PeerAction::Deny,
        "complete" | "poll" => PeerAction::Complete,
        "identities" | "identity" => PeerAction::Identities,
        "set-profile" => PeerAction::SetProfile,
        "revoke" => PeerAction::Revoke,
        "help" | "-h" | "--help" => return Ok(args),
        other => {
            return Err(CallerError::Config(format!(
                "unknown peer subcommand '{other}' (expected invite/join/request/requests/approve/deny/complete/identities/set-profile/revoke)"
            )));
        }
    };

    let mut personal = false;
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--card-url" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --card-url".into()))?;
                args.card_url = Some(value.clone());
            }
            "--label" | "--name" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --label".into()))?;
                args.label = Some(value.clone());
            }
            "--client-name" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --client-name".into()))?;
                args.client_name = Some(value.clone());
            }
            "--personal" if matches!(args.action, PeerAction::Invite | PeerAction::Request) => {
                personal = true;
            }
            "--folder"
                if matches!(
                    args.action,
                    PeerAction::Invite | PeerAction::Approve | PeerAction::SetProfile
                ) =>
            {
                if args.folders.as_ref().is_some_and(Vec::is_empty) {
                    return Err(CallerError::Config(
                        "Cannot combine --clear-folders and --folder".into(),
                    ));
                }
                let path = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --folder".into()))?;
                args.folders
                    .get_or_insert_with(Vec::new)
                    .push(PathBuf::from(path));
            }
            "--clear-folders"
                if args.action == PeerAction::SetProfile && args.folders.is_none() =>
            {
                args.folders = Some(Vec::new());
            }
            "--profile" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --profile".into()))?;
                // Loud, local-only validation: a typo'd profile must fail
                // here, not silently degrade to a presence-only grant.
                // Aliases resolve to their canonical name; wire-side
                // parsing stays lenient (see `require_known_profile`).
                args.profile = Some(crate::peer::access_policy::require_known_profile(value)?);
            }
            "--requester-card-url" => {
                let value = iter.next().ok_or_else(|| {
                    CallerError::Config("missing value for --requester-card-url".into())
                })?;
                args.requester_card_url = Some(value.clone());
            }
            "--port" => {
                let value = iter
                    .next()
                    .ok_or_else(|| CallerError::Config("missing value for --port".into()))?;
                args.port = value
                    .parse()
                    .map_err(|_| CallerError::Config(format!("invalid --port value '{value}'")))?;
            }
            "-h" | "--help" => {
                args.action = PeerAction::Help;
                return Ok(args);
            }
            "--" => {
                // Standard end-of-flags separator: everything after is
                // positional, however it starts.
                for rest in iter.by_ref() {
                    take_positional(&mut args, rest)?;
                }
            }
            other if other.starts_with("--") => {
                return Err(CallerError::Config(format!("unknown peer flag '{other}'")));
            }
            other if other.starts_with('-') => {
                // Request ids are opaque tokens; historically base64url,
                // where 1 in 64 starts with '-'. When the action still
                // expects its positional code/id, a single-dash token is
                // that value, not a flag typo.
                if expects_code_or_id(&args) {
                    take_positional(&mut args, other)?;
                } else {
                    return Err(CallerError::Config(format!("unknown peer flag '{other}'")));
                }
            }
            other => take_positional(&mut args, other)?,
        }
    }

    if personal && args.profile.is_none() {
        args.profile = Some(crate::peer::access_policy::PERSONAL_PROFILE.into());
    }
    Ok(args)
}

/// Whether the parsed action takes a positional code/id that is still
/// unfilled. (`set-profile` also takes a positional, but it is a hex
/// fingerprint, which can never start with '-', so it stays out of the
/// single-dash tolerance this gates.)
fn expects_code_or_id(args: &PeerArgs) -> bool {
    matches!(
        args.action,
        PeerAction::Approve | PeerAction::Deny | PeerAction::Complete | PeerAction::Revoke
    ) && args.code_or_id.is_none()
}

/// Assign a positional argument according to the action's grammar.
fn take_positional(args: &mut PeerArgs, other: &str) -> Result<(), CallerError> {
    match args.action {
        PeerAction::Join if args.invite.is_none() => {
            args.invite = Some(other.to_string());
        }
        PeerAction::Request if args.target_url.is_none() => {
            args.target_url = Some(other.to_string());
        }
        PeerAction::Approve
        | PeerAction::Deny
        | PeerAction::Complete
        | PeerAction::SetProfile
        | PeerAction::Revoke
            if args.code_or_id.is_none() =>
        {
            args.code_or_id = Some(other.to_string());
        }
        PeerAction::Invite => {
            return Err(CallerError::Config(format!(
                "unexpected argument '{other}' for `intendant peer invite`"
            )));
        }
        PeerAction::Join => {
            return Err(CallerError::Config(format!(
                "unexpected extra invite argument '{other}'"
            )));
        }
        PeerAction::Request => {
            return Err(CallerError::Config(format!(
                "unexpected extra target argument '{other}'"
            )));
        }
        PeerAction::Approve | PeerAction::Deny | PeerAction::Complete => {
            return Err(CallerError::Config(format!(
                "unexpected extra request argument '{other}'"
            )));
        }
        PeerAction::SetProfile | PeerAction::Revoke => {
            return Err(CallerError::Config(format!(
                "unexpected extra identity argument '{other}'"
            )));
        }
        PeerAction::Requests | PeerAction::Identities => {
            return Err(CallerError::Config(format!(
                "unexpected argument '{other}' for this peer subcommand"
            )));
        }
        PeerAction::Help => {}
    }
    Ok(())
}

fn print_help() {
    println!("Intendant peer pairing");
    println!();
    println!("USAGE:");
    println!("    intendant peer invite [--card-url URL] [--label NAME] [--client-name NAME] [--personal] [--profile PROFILE]");
    println!("    intendant peer join <INVITE> [--label NAME]");
    println!(
        "    intendant peer request <TARGET_URL> [--label NAME] [--personal] [--profile PROFILE]"
    );
    println!("    intendant peer requests");
    println!("    intendant peer approve <CODE_OR_ID> [--profile PROFILE]");
    println!("    intendant peer deny <CODE_OR_ID>");
    println!("    intendant peer complete <REQUEST_ID> [--label NAME]");
    println!("    intendant peer identities");
    println!("    intendant peer set-profile <FINGERPRINT> --profile <NAME>");
    println!("    intendant peer revoke <FINGERPRINT_OR_LABEL>");
    println!();
    println!("ACTIONS:");
    println!("    invite        Issue a secret peer invite from this daemon");
    println!("    join          Import an invite and write/update [[peer]] in intendant.toml");
    println!("    request       Ask a target daemon for peer access");
    println!("    requests      List pending incoming peer access requests");
    println!("    approve       Approve an incoming access request and issue its cert");
    println!("    deny          Deny an incoming access request");
    println!("    complete      Poll an outgoing access request and install it if approved");
    println!("    identities    List approved/revoked inbound peer identities");
    println!("    set-profile   Change an approved inbound identity's profile (no re-pairing)");
    println!("    revoke        Revoke an inbound peer identity certificate");
    println!();
    println!("FLAGS:");
    println!("    --card-url <URL>     Agent Card URL to store in the invite");
    println!("                         (also accepts a base http(s) URL or ws(s) /ws URL)");
    println!("    --port <N>           Port for the default Agent Card URL (default 8765)");
    println!("    --label <NAME>       Display label for this peer in the joining daemon");
    println!("    --client-name <NAME> Common name hint for the issued client certificate");
    println!("    --folder PATH        Restricted profiles only. Share an absolute folder on invite, approve or set-profile. Repeat to replace the folder list.");
    println!("    --clear-folders      Remove all shared folders on set-profile.");
    println!("    --personal           Full one-way control as the daemon OS account (peer-root), including files and shell. An explicit --profile overrides this.");
    println!("    --profile <NAME>     Peer access level for requests, invitations, approvals or changes. Unspecified non-personal pairings default to read-only-display.");
    println!("    --requester-card-url <URL>  Optional Agent Card URL for the requesting daemon");
    println!();
    println!("NOTES:");
    println!("    Run invite on the daemon that will accept inbound peer connections.");
    println!("    Run join on the daemon that should connect to it.");
    println!("    The invite contains a client private key; treat it as a secret.");
    println!("    --profile accepts only known profile names (aliases resolve; typos error).");
    println!("    set-profile takes the fingerprint (or unique prefix) shown by identities;");
    println!("    the daemon rereads identities per request, so the new profile applies on");
    println!("    the peer's next request — no daemon restart or re-pairing needed.");
}

fn cmd_invite(args: PeerArgs) -> Result<(), CallerError> {
    let outcome = create_invite(InviteOptions {
        card_url: args.card_url,
        label: args.label,
        client_name: args.client_name,
        profile: args.profile,
        folders: args.folders.unwrap_or_default(),
        port: args.port,
    })?;
    let invite = outcome.invite;
    let encoded = outcome.encoded;
    let server_cert_fingerprint = outcome.server_cert_fingerprint;

    println!(
        ":: issued one-way peer invite for {} ({})",
        invite.card_url, outcome.profile
    );
    println!(":: pinned server cert fingerprint: {server_cert_fingerprint}");
    println!(":: this invite contains a client private key; paste it only to the daemon that should connect");
    warn_if_configured_gateway_not_client_auth_armed();
    println!("{encoded}");
    Ok(())
}

fn cmd_join(args: PeerArgs) -> Result<(), CallerError> {
    let invite_text = match args.invite {
        Some(invite) => invite,
        None if !io::stdin().is_terminal() => {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input)?;
            input
        }
        None => {
            return Err(CallerError::Config(
                "`intendant peer join` requires an invite argument or stdin".into(),
            ));
        }
    };
    let invite = decode_invite(invite_text.trim())?;
    let mut project = Project::detect()?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let outcome = join_peer_invite(&mut project, &cert_dir, invite, args.label.as_deref())?;

    let action = if outcome.updated_existing {
        "updated"
    } else {
        "added"
    };
    println!(":: {action} peer {}", outcome.card_url);
    println!(":: wrote {}", outcome.config_path.display());
    println!(":: client cert: {}", outcome.client_cert_path.display());
    println!(":: client key:  {}", outcome.client_key_path.display());
    println!(":: restart or reload the daemon to connect from startup config");
    Ok(())
}

async fn cmd_request(args: PeerArgs) -> Result<(), CallerError> {
    let target_url = args.target_url.ok_or_else(|| {
        CallerError::Config("`intendant peer request` requires a target URL".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let outgoing = crate::peer::access_request::initiate_access_request(
        &cert_dir,
        crate::peer::access_request::InitiateAccessRequestOptions {
            target_url,
            requester_label: args.label,
            requested_profile: args.profile,
            requester_card_url: args.requester_card_url,
            requested_class: None,
        },
    )
    .await?;
    println!(":: access request sent to {}", outgoing.target_card_url);
    println!(":: request id: {}", outgoing.request_id);
    println!(":: approval code: {}", outgoing.code);
    println!(
        ":: pinned target cert fingerprint: {} (compare out-of-band with the target operator)",
        outgoing.server_cert_fingerprint
    );
    println!(
        ":: approve on the target with: intendant peer approve {}",
        outgoing.code
    );
    println!(
        ":: after approval run: intendant peer complete {}",
        outgoing.request_id
    );
    Ok(())
}

fn cmd_requests() -> Result<(), CallerError> {
    let cert_dir = access::backend::select_backend().cert_dir();
    let requests = crate::peer::access_request::list_requests(&cert_dir)?;
    if requests.is_empty() {
        println!(":: no peer access requests");
        return Ok(());
    }
    for request in requests {
        let caller = match request.requester_daemon_id.as_deref() {
            // A stored tier claim only exists when it was signed inside
            // the verified caller-ID (docs/src/trust-tiers.md § Where
            // fleet metadata rides), so it always rides the verified arm.
            Some(id) => match request.requester_tier.as_deref() {
                Some(tier) => format!(
                    "caller={}… (verified, says: {tier})",
                    &id[..id.len().min(12)]
                ),
                None => format!("caller={}… (verified)", &id[..id.len().min(12)]),
            },
            None => "caller=unverified".to_string(),
        };
        println!(
            "{}  {:?}  {}  {}  profile={}  {}  expires={}",
            request.code,
            request.status,
            // The lane an approval mints — an owner scanning the list
            // must see which requests are AGENT enrollments.
            match request.class {
                crate::access::access_policy::IdentityClass::Peer => "peer",
                crate::access::access_policy::IdentityClass::Agent => "AGENT",
            },
            request.requester_label,
            request
                .requested_profile
                .as_deref()
                .unwrap_or(crate::peer::access_policy::DEFAULT_PROFILE),
            caller,
            request.expires_at_unix
        );
    }
    Ok(())
}

fn cmd_approve(args: PeerArgs) -> Result<(), CallerError> {
    let code = args.code_or_id.ok_or_else(|| {
        CallerError::Config("`intendant peer approve` requires a code or request id".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let request = crate::peer::access_request::approve_request_with_folders(
        &cert_dir,
        &code,
        args.profile.as_deref(),
        args.folders.as_deref().unwrap_or_default(),
    )?;
    println!(
        ":: approved {} access request {} for {}",
        match request.class {
            crate::access::access_policy::IdentityClass::Peer => "peer",
            crate::access::access_policy::IdentityClass::Agent => "AGENT",
        },
        request.code,
        request.requester_label
    );
    println!(
        ":: approved profile: {}",
        request
            .approved_profile
            .as_deref()
            .unwrap_or(crate::peer::access_policy::DEFAULT_PROFILE)
    );
    warn_if_configured_gateway_not_client_auth_armed();
    Ok(())
}

fn cmd_deny(args: PeerArgs) -> Result<(), CallerError> {
    let code = args.code_or_id.ok_or_else(|| {
        CallerError::Config("`intendant peer deny` requires a code or request id".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let request = crate::peer::access_request::deny_request(&cert_dir, &code)?;
    println!(
        ":: denied peer access request {} for {}",
        request.code, request.requester_label
    );
    Ok(())
}

async fn cmd_complete(args: PeerArgs) -> Result<(), CallerError> {
    let request_id = args.code_or_id.ok_or_else(|| {
        CallerError::Config("`intendant peer complete` requires a request id".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let mut project = Project::detect()?;
    let outcome = crate::peer::access_request::poll_access_request(
        &mut project,
        &cert_dir,
        &request_id,
        args.label.as_deref(),
    )
    .await?;
    match outcome.install {
        Some(install) => {
            let action = if install.updated_existing {
                "updated"
            } else {
                "added"
            };
            println!(":: {action} peer {}", install.card_url);
            println!(":: wrote {}", install.config_path.display());
            println!(":: client cert: {}", install.client_cert_path.display());
            println!(":: client key:  {}", install.client_key_path.display());
        }
        None => {
            println!(
                ":: request {} is {:?}; approve it on the target first",
                outcome.code, outcome.status
            );
        }
    }
    Ok(())
}

fn cmd_identities() -> Result<(), CallerError> {
    let cert_dir = access::backend::select_backend().cert_dir();
    let identities = crate::peer::access_policy::list_identities(&cert_dir)?;
    if identities.is_empty() {
        println!(":: no inbound peer identities");
        return Ok(());
    }
    for identity in identities {
        println!(
            "{}  {:?}  {}  profile={}  label={}{}{}",
            identity.fingerprint,
            identity.status,
            match identity.class {
                crate::access::access_policy::IdentityClass::Peer => "peer",
                crate::access::access_policy::IdentityClass::Agent => "AGENT",
            },
            identity.profile,
            identity.label,
            identity
                .request_id
                .as_deref()
                .map(|id| format!("  request_id={id}"))
                .unwrap_or_default(),
            identity
                .card_url
                .as_deref()
                .map(|url| format!("  card_url={url}"))
                .unwrap_or_default(),
        );
        if identity.filesystem_scope().is_none() {
            println!("  files and shell: full OS account");
        } else if identity.profile == crate::peer::access_policy::PERSONAL_PROFILE {
            println!("  files and shell: restricted");
        }
        for (mode, roots) in [
            ("read", identity.filesystem.read_roots),
            ("write", identity.filesystem.write_roots),
        ] {
            for root in roots {
                println!("  {mode} folder: {}", root.display());
            }
        }
    }
    Ok(())
}

fn cmd_set_profile(args: PeerArgs) -> Result<(), CallerError> {
    let selector = args.code_or_id.ok_or_else(|| {
        CallerError::Config(
            "`intendant peer set-profile` requires an identity fingerprint (see `intendant peer identities`)"
                .into(),
        )
    })?;
    let profile = args.profile.ok_or_else(|| {
        CallerError::Config("`intendant peer set-profile` requires --profile <NAME>".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let change = crate::peer::access_policy::set_identity_profile_and_folders(
        &cert_dir,
        &selector,
        &profile,
        args.folders.as_deref(),
    )?;
    println!(
        ":: peer identity {} ({}) profile: {} -> {}",
        change.record.fingerprint,
        change.record.label,
        change.previous_profile,
        change.record.profile
    );
    if change.record.filesystem_scope().is_none() {
        println!(":: full control uses this daemon’s OS account for files and shell");
    } else if args.folders.is_some() {
        println!(
            ":: shared folders updated ({} read-only, {} writable)",
            change.record.filesystem.read_roots.len(),
            change.record.filesystem.write_roots.len()
        );
    }
    println!(":: takes effect on the peer's next request; no daemon restart needed");
    Ok(())
}

fn cmd_revoke(args: PeerArgs) -> Result<(), CallerError> {
    let identity = args.code_or_id.ok_or_else(|| {
        CallerError::Config("`intendant peer revoke` requires a fingerprint or label".into())
    })?;
    let cert_dir = access::backend::select_backend().cert_dir();
    let record = crate::peer::access_policy::revoke_identity(&cert_dir, &identity)?;
    println!(
        ":: revoked peer identity {} for {}",
        record.fingerprint, record.label
    );
    println!(":: profile was {}", record.profile);
    Ok(())
}

pub fn create_invite(options: InviteOptions) -> Result<InviteOutcome, CallerError> {
    let cert_dir = access::backend::select_backend().cert_dir();
    // Best effort, mirroring the doorbell caller-ID stance: a box whose
    // identity key cannot load still issues a (version 1) invite — the
    // joiner just keeps legacy raw-pin verification.
    let identity = match crate::daemon_identity::DaemonIdentity::load_or_create_default() {
        Ok(identity) => Some(identity),
        Err(e) => {
            eprintln!(":: peer invite: daemon identity unavailable ({e}); issuing a v1 invite without an identity key");
            None
        }
    };
    create_invite_from_cert_dir(&cert_dir, options, identity.as_ref())
}

pub fn create_invite_from_cert_dir(
    cert_dir: &Path,
    options: InviteOptions,
    identity: Option<&crate::daemon_identity::DaemonIdentity>,
) -> Result<InviteOutcome, CallerError> {
    let profile = crate::peer::access_policy::require_known_profile(
        options
            .profile
            .as_deref()
            .unwrap_or(crate::peer::access_policy::DEFAULT_PROFILE),
    )?;
    let label = options.label.unwrap_or_else(access::resolve_host_label);
    let client_name = options
        .client_name
        .unwrap_or_else(|| "Unnamed Intendant daemon".to_string());
    let card_url = match options.card_url {
        Some(url) => normalize_card_url(&url)?,
        None => default_card_url(cert_dir, options.port)?,
    };
    let client_identity =
        access::certs::issue_client_identity(cert_dir, &client_name).map_err(access_error)?;
    let client_fingerprint =
        crate::peer::access_policy::fingerprint_pem(&client_identity.cert_pem)?;
    let server_cert_fingerprint = access::certs::read_server_cert_fingerprint(cert_dir)
        .ok_or_else(|| {
            CallerError::Config(format!(
                "no server.crt found in {} — run `intendant access setup` first",
                cert_dir.display()
            ))
        })?;

    crate::peer::transport::pinning::parse_fingerprint(&server_cert_fingerprint).map_err(|e| {
        CallerError::Config(format!("local server cert fingerprint is invalid: {e}"))
    })?;
    crate::peer::access_policy::write_approved_peer_with_folders(
        cert_dir,
        &client_fingerprint,
        &client_name,
        &profile,
        Some(&card_url),
        None,
        &options.folders,
    )?;

    let daemon_identity_public_key = identity.map(|identity| identity.public_key_b64u());
    let invite = PeerInvite {
        // Version 2 = carries the issuer's daemon-identity public key;
        // pre-B2 joiners refuse it loudly ("unsupported peer invite
        // version 2") rather than silently dropping the key.
        version: if daemon_identity_public_key.is_some() {
            2
        } else {
            1
        },
        card_url,
        label: Some(label),
        server_cert_fingerprint: Some(server_cert_fingerprint.clone()),
        daemon_identity_public_key,
        client_cert_pem: client_identity.cert_pem,
        client_key_pem: client_identity.key_pem,
        issued_at_unix: crate::access::access_policy::unix_timestamp(),
    };
    let encoded = encode_invite(&invite)?;
    Ok(InviteOutcome {
        invite,
        encoded,
        profile,
        server_cert_fingerprint,
    })
}

pub fn encode_invite(invite: &PeerInvite) -> Result<String, CallerError> {
    let json = serde_json::to_vec(invite)?;
    Ok(format!("{}{}", INVITE_PREFIX, URL_SAFE_NO_PAD.encode(json)))
}

pub fn decode_invite(input: &str) -> Result<PeerInvite, CallerError> {
    let trimmed = input.trim();
    let payload = trimmed.strip_prefix(INVITE_PREFIX).unwrap_or(trimmed);
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|e| CallerError::Config(format!("invalid peer invite encoding: {e}")))?;
    let invite: PeerInvite = serde_json::from_slice(&bytes)?;
    validate_invite(&invite)?;
    Ok(invite)
}

fn validate_invite(invite: &PeerInvite) -> Result<(), CallerError> {
    // v1 = legacy (no identity key); v2 = carries the issuer's
    // daemon-identity public key. Anything newer refuses — fail closed
    // on formats this build cannot validate.
    if !matches!(invite.version, 1 | 2) {
        return Err(CallerError::Config(format!(
            "unsupported peer invite version {}",
            invite.version
        )));
    }
    if invite.card_url.trim().is_empty() {
        return Err(CallerError::Config(
            "peer invite has an empty card_url".into(),
        ));
    }
    if invite.client_cert_pem.trim().is_empty() || invite.client_key_pem.trim().is_empty() {
        return Err(CallerError::Config(
            "peer invite is missing the client certificate or key".into(),
        ));
    }
    if let Some(fp) = &invite.server_cert_fingerprint {
        crate::peer::transport::pinning::parse_fingerprint(fp).map_err(|e| {
            CallerError::Config(format!("peer invite has invalid server fingerprint: {e}"))
        })?;
    }
    match invite.daemon_identity_public_key.as_deref() {
        Some(key) => {
            validate_identity_public_key(key).map_err(|e| {
                CallerError::Config(format!("peer invite has an invalid identity key: {e}"))
            })?;
        }
        None if invite.version >= 2 => {
            return Err(CallerError::Config(
                "peer invite version 2 is missing its daemon identity key".into(),
            ));
        }
        None => {}
    }
    Ok(())
}

/// Shared shape check for a pairing-carried Ed25519 daemon-identity
/// public key: base64url (unpadded) decoding to exactly 32 bytes.
pub fn validate_identity_public_key(key: &str) -> Result<(), String> {
    let bytes = URL_SAFE_NO_PAD
        .decode(key.trim())
        .map_err(|e| format!("not base64url: {e}"))?;
    if bytes.len() != 32 {
        return Err(format!(
            "expected a 32-byte Ed25519 public key, got {} bytes",
            bytes.len()
        ));
    }
    Ok(())
}

pub fn join_peer_invite(
    project: &mut Project,
    cert_dir: &Path,
    invite: PeerInvite,
    label_override: Option<&str>,
) -> Result<JoinOutcome, CallerError> {
    validate_invite(&invite)?;

    let peer_dir = cert_dir
        .join("peers")
        .join(storage_slug(invite.label.as_deref(), &invite.card_url));
    std::fs::create_dir_all(&peer_dir)?;

    let cert_path = peer_dir.join("client.crt");
    let key_path = peer_dir.join("client.key");
    std::fs::write(&cert_path, invite.client_cert_pem.as_bytes())?;
    write_secret_file(&key_path, &invite.client_key_pem)?;

    let label = label_override
        .map(str::to_string)
        .or_else(|| invite.label.clone());
    let pins = invite
        .server_cert_fingerprint
        .clone()
        .map(|fp| vec![fp])
        .unwrap_or_default();

    let existing = project
        .config
        .peers
        .iter_mut()
        .find(|peer| peer.card_url.as_deref() == Some(invite.card_url.as_str()));
    let updated_existing = existing.is_some();
    match existing {
        Some(peer) => {
            if label.is_some() {
                peer.label = label;
            }
            peer.client_cert = Some(cert_path.to_string_lossy().into_owned());
            peer.client_key = Some(key_path.to_string_lossy().into_owned());
            if !pins.is_empty() {
                peer.pinned_fingerprints = pins;
            }
            // A v2 invite refreshes the paired identity key; a v1
            // re-join keeps whatever an earlier v2 pairing persisted
            // (never silently downgrade verification).
            if invite.daemon_identity_public_key.is_some() {
                peer.identity_public_key = invite.daemon_identity_public_key.clone();
            }
        }
        None => {
            project.config.peers.push(PeerConfig {
                card_url: Some(invite.card_url.clone()),
                label,
                client_cert: Some(cert_path.to_string_lossy().into_owned()),
                client_key: Some(key_path.to_string_lossy().into_owned()),
                pinned_fingerprints: pins,
                identity_public_key: invite.daemon_identity_public_key.clone(),
                ..Default::default()
            });
        }
    }

    project.save_config()?;
    Ok(JoinOutcome {
        card_url: invite.card_url,
        config_path: project.root.join("intendant.toml"),
        client_cert_path: cert_path,
        client_key_path: key_path,
        updated_existing,
    })
}

fn default_card_url(cert_dir: &Path, port: u16) -> Result<String, CallerError> {
    let host = access::certs::current_cert_ip(cert_dir).map_err(access_error)?;
    Ok(format!(
        "https://{}:{}{}",
        url_host(&host),
        port,
        AGENT_CARD_PATH
    ))
}

pub fn normalize_card_url(raw: &str) -> Result<String, CallerError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(CallerError::Config("--card-url cannot be empty".into()));
    }

    let http = if let Some(rest) = trimmed.strip_prefix("wss://") {
        format!("https://{}", trim_ws_path(rest))
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        format!("http://{}", trim_ws_path(rest))
    } else if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        return Err(CallerError::Config(format!(
            "--card-url must start with http://, https://, ws://, or wss:// (got {raw:?})"
        )));
    };

    if http.ends_with(AGENT_CARD_PATH) {
        return Ok(http);
    }
    let base = http
        .strip_suffix("/ws")
        .unwrap_or(&http)
        .trim_end_matches('/');
    Ok(format!("{base}{AGENT_CARD_PATH}"))
}

fn trim_ws_path(rest: &str) -> &str {
    rest.strip_suffix("/ws")
        .unwrap_or(rest)
        .trim_end_matches('/')
}

fn url_host(host: &str) -> String {
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(_)) => format!("[{host}]"),
        _ => host.to_string(),
    }
}

pub fn storage_slug(label: Option<&str>, card_url: &str) -> String {
    let raw = label
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| storage_name_from_card_url(card_url));
    let mut sanitized = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            sanitized.push(ch.to_ascii_lowercase());
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
        if sanitized.len() >= 40 {
            break;
        }
    }
    let sanitized = sanitized.trim_matches('-');
    let base = if sanitized.is_empty() {
        "peer"
    } else {
        sanitized
    };
    format!("{base}-{}", &sha256_hex(card_url.as_bytes())[..12])
}

fn storage_name_from_card_url(card_url: &str) -> String {
    let without_scheme = card_url
        .strip_prefix("https://")
        .or_else(|| card_url.strip_prefix("http://"))
        .unwrap_or(card_url);
    without_scheme
        .split('/')
        .next()
        .unwrap_or("peer")
        .trim_matches(|c| c == '[' || c == ']')
        .to_string()
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn write_secret_file(path: &Path, contents: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents.as_bytes())?;
    }
    Ok(())
}

fn access_error(err: access::AccessError) -> CallerError {
    CallerError::Config(err.to_string())
}

#[cfg(test)]
mod personal_tests {
    use super::*;
    use crate::peer::access_policy::{self, PeerOperation};

    #[test]
    fn only_personal_requests_and_invites_default_to_full_control() {
        let parse = |line: &str| {
            parse_args(
                &line
                    .split_whitespace()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            )
        };
        for line in ["request https://qa.example", "invite"] {
            assert_eq!(parse(line).unwrap().profile, None);
            assert_eq!(
                parse(&format!("{line} --personal"))
                    .unwrap()
                    .profile
                    .as_deref(),
                Some("peer-root")
            );
            for options in [
                "--profile task-runner --personal",
                "--personal --profile task-runner",
            ] {
                assert_eq!(
                    parse(&format!("{line} {options}"))
                        .unwrap()
                        .profile
                        .as_deref(),
                    Some("task-runner")
                );
            }
        }
        assert!(parse("approve ABCD-1234 --personal").is_err());
        assert!(parse("request https://qa.example --folder /tmp").is_err());
        assert!(
            parse("set-profile abcd --profile file-operator --folder /tmp --clear-folders")
                .is_err()
        );
        assert_eq!(
            parse("set-profile abcd --profile file-operator --folder a --folder b")
                .unwrap()
                .folders
                .unwrap()
                .len(),
            2
        );
        assert!(parse("invite --personal --profile bad").is_err());
    }

    #[test]
    fn issuing_a_personal_invitation_creates_one_direction_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let names = access::certs::ServerNames::new(
            "192.0.2.1".parse().unwrap(),
            [],
            ["example.test".to_string()],
        )
        .unwrap();
        access::certs::ensure_certs(root, &names, "test", false).unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut project = Project::from_root(other.path().to_path_buf()).unwrap();
        for (profile, expected) in [
            (Some(access_policy::PERSONAL_PROFILE), "peer-root"),
            (None, "read-only-display"),
            (Some("task-runner"), "task-runner"),
        ] {
            let outcome = create_invite_from_cert_dir(
                root,
                InviteOptions {
                    card_url: Some("https://example.test".into()),
                    label: Some("target".into()),
                    client_name: Some("personal-test".into()),
                    profile: profile.map(str::to_owned),
                    ..InviteOptions::default()
                },
                None,
            )
            .unwrap();
            assert_eq!(outcome.profile, expected);
            let invite = decode_invite(&outcome.encoded).unwrap();
            let fp = access_policy::fingerprint_pem(&invite.client_cert_pem).unwrap();
            let role = access_policy::lookup_identity(root, &fp)
                .unwrap()
                .unwrap()
                .profile;
            assert_eq!(role, expected);
            assert!(!access_policy::profile_allows_operation(
                &role,
                PeerOperation::AccessManage
            ));
            assert!(!access_policy::profile_allows_operation(
                &role,
                PeerOperation::CredentialsManage
            ));
            join_peer_invite(&mut project, other.path(), invite, None).unwrap();
            assert!(access_policy::list_identities(other.path())
                .unwrap()
                .is_empty());
        }
        assert_eq!(project.config.peers.len(), 1);
        assert_eq!(access_policy::list_identities(root).unwrap().len(), 3);
    }
}
