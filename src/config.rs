//! The `oms.toml` bootstrap file.
//!
//! Holds the settings that cannot live in the database, because they are what
//! tells the process how to reach it — plus the master key, which must not live
//! in the thing it encrypts. Everything else belongs in Postgres and is managed
//! from the cockpit.
//!
//! Every field is optional. The file is one tier in the flag → env → file →
//! default chain, so a half-filled file is normal rather than an error.
//!
//! `oms init` generates `[database]`, `[oms]` and `[server]` for you.
//! `[auth.oidc]` is not — enabling login is opt-in and added by hand. A
//! representative file looks like this:
//!
//! ```toml
//! [database]
//! host = "localhost"
//! port = 5432
//! username = "postgres"
//! database = "ods"
//!
//! [oms]
//! password = "generated-by-init"
//! master_key = "base64:generated-by-init"
//!
//! [server]
//! bind_addr = "localhost:3001"
//!
//! # Uncomment to enable OIDC login. With no [auth.oidc] block at all, login
//! # stays off and the OMS behaves exactly as it does today: /auth/* returns
//! # 404 and nothing else changes.
//! #
//! # The client secret is NOT set here — it comes from the
//! # OMS_OIDC_CLIENT_SECRET environment variable and is never written to this
//! # file.
//! #
//! # [auth.oidc]
//! # issuer = "https://idp.example.com/realms/oms"
//! # client_id = "oms"
//! # public_base_url = "https://oms.example.com"   # or set OMS_PUBLIC_BASE_URL
//! # scopes = ["openid", "profile", "email"]      # default shown
//! # required_claim = "groups"                     # optional gate; needs both
//! # required_claim_value = "oms-traders"           # halves to take effect
//! # idle_ttl_minutes = 30                          # default shown
//! # absolute_ttl_hours = 12                        # default shown
//! ```
//!
//! See "Enabling login (OIDC)" in `README.md` for what to register at the
//! identity provider.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

/// The file's name in every location it is searched for. There is no
/// `--config` flag — `OMS_CONFIG` is the only override.
pub const DEFAULT_FILENAME: &str = "oms.toml";

/// The machine-wide location, searched last and never written by `oms init`
/// (that would need root); an operator who wants it puts the file there.
pub const SYSTEM_PATH: &str = "/etc/oms/oms.toml";

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub database: DatabaseSection,
    #[serde(default)]
    pub oms: OmsSection,
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub auth: AuthSection,
    #[serde(default)]
    pub fix_acceptor: FixAcceptorSection,
    #[serde(default)]
    pub options: OptionsSection,
    /// Removed with co-located strategies. Still accepted (and dropped) so an
    /// oms.toml written before then keeps loading.
    #[serde(default, skip_serializing, rename = "control_link")]
    _control_link: Option<toml::Value>,
}

/// The option model's inputs.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OptionsSection {
    /// Continuous risk-free rate, 0.04 = 4 %. `OMS_RISK_FREE_RATE` wins over it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk_free_rate: Option<f64>,
}

/// The rate the option model uses when nothing sets one.
pub const DEFAULT_RISK_FREE_RATE: f64 = 0.04;

/// The option model's risk-free rate: `OMS_RISK_FREE_RATE`, else `[options].risk_free_rate`,
/// else 4 %. Read once.
pub fn risk_free_rate() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        let file = load().and_then(|c| c.options.risk_free_rate);
        rate_from(std::env::var("OMS_RISK_FREE_RATE").ok().as_deref(), file)
    })
}

/// A finite rate between -10 % and 100 % from the environment, else the file's, else the default.
fn rate_from(env: Option<&str>, file: Option<f64>) -> f64 {
    let sane = |r: f64| r.is_finite() && (-0.1..1.0).contains(&r);
    env.and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|r| sane(*r))
        .or(file.filter(|r| sane(*r)))
        .unwrap_or(DEFAULT_RISK_FREE_RATE)
}

/// Where strategies log on over FIX (TLS only). All three set, or no acceptor.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FixAcceptorSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// PEM certificate the acceptor presents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub certificate: Option<String>,
    /// PEM private key for `certificate`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixAcceptorSettings {
    pub port: u16,
    pub certificate: String,
    pub private_key: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Superuser *name* only. Its password is prompted, never stored — that
    /// credential can drop the database.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OmsSection {
    /// Password for the `oms` role the server connects as. Generated by `oms init`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// `base64:`-prefixed 32 bytes. Losing this loses every stored credential.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub master_key: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind_addr: Option<String>,
    /// The removed shared admin password. Still parsed so an old `oms.toml`
    /// loads (`deny_unknown_fields`), then ignored with a warning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin_password: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AuthSection {
    /// The browser-facing origin of this server (CSRF origin check, cookie
    /// scheme, OIDC redirect URI). `[auth.oidc].public_base_url` is the
    /// deprecated fallback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
    #[serde(default)]
    pub policy: AuthPolicy,
    /// Let people create their own account from the sign-in page (default
    /// true). The very first account is always possible: it becomes the admin.
    #[serde(default = "default_true")]
    pub enable_signup: bool,
    /// The account role a self-signup gets (default `pending`).
    #[serde(default)]
    pub default_user_role: DefaultUserRole,
    #[serde(default)]
    pub local: LocalSection,
    #[serde(default)]
    pub session: SessionSection,
    #[serde(default)]
    pub oidc: OidcSection,
}

impl Default for AuthSection {
    fn default() -> Self {
        Self {
            public_base_url: None,
            policy: AuthPolicy::default(),
            enable_signup: true,
            default_user_role: DefaultUserRole::default(),
            local: LocalSection::default(),
            session: SessionSection::default(),
            oidc: OidcSection::default(),
        }
    }
}

/// The account role of a new self-signup (local or SSO).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DefaultUserRole {
    /// Signed in, but sees nothing until an admin approves the account.
    #[default]
    Pending,
    /// Active at once, with no portfolio access until an admin grants some.
    User,
}

/// Which sign-in methods are allowed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthPolicy {
    #[default]
    LocalAndSso,
    SsoOnly,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSection {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Force TOTP on every local account. Off by default: TOTP is then
    /// optional, but an enrolled user still needs their code to sign in.
    #[serde(default)]
    pub require_mfa: bool,
}

impl Default for LocalSection {
    fn default() -> Self {
        Self { enabled: true, require_mfa: false }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_ttl_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub absolute_ttl_hours: Option<i64>,
}

/// Resolved `[auth]` / `[auth.session]` settings, independent of whether OIDC
/// is configured. Local login and the session routes depend on these alone.
#[derive(Debug)]
pub struct AuthSettings {
    pub public_base_url: Option<String>,
    pub policy: AuthPolicy,
    /// Effective: `[auth.local].enabled` and not `policy = "sso_only"`.
    pub local_enabled: bool,
    /// `[auth.local].require_mfa`.
    pub require_mfa: bool,
    /// `[auth].enable_signup` (only meaningful with local sign-in on).
    pub enable_signup: bool,
    pub default_user_role: DefaultUserRole,
    pub ttl: crate::sessions::SessionTtl,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OidcSection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_claim: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_claim_value: Option<String>,
    /// Deprecated: use `[auth.session].idle_ttl_minutes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_ttl_minutes: Option<i64>,
    /// Deprecated: use `[auth.session].absolute_ttl_hours`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub absolute_ttl_hours: Option<i64>,
    /// Accept an `email_verified` claim as proof of the email (default true).
    #[serde(default = "default_true")]
    pub trust_email_verified: bool,
    /// Authentication methods references (`amr`) the ID token must carry for
    /// the session to count as MFA-verified (order actions and admin changes
    /// need it). Empty (the default) trusts the identity provider's own MFA
    /// policy: every OIDC login counts as MFA-verified.
    #[serde(default)]
    pub require_amr: Vec<String>,
    /// An unknown SSO identity creates an account (role
    /// `[auth].default_user_role`) instead of being refused (default false).
    #[serde(default)]
    pub enable_signup: bool,
    /// An unknown SSO identity whose *verified* email matches an existing
    /// account is linked to it (default false). Trusts the provider's email
    /// verification completely: see the docs before turning it on.
    #[serde(default)]
    pub merge_accounts_by_email: bool,
}

#[derive(Debug)]
pub struct OidcSettings {
    pub issuer: String,
    pub client_id: String,
    pub public_base_url: String,
    pub scopes: Vec<String>,
    pub required_claim: Option<(String, String)>,
    #[allow(dead_code)] // superseded by auth_settings().ttl
    pub ttl: crate::sessions::SessionTtl,
    pub trust_email_verified: bool,
    pub require_amr: Vec<String>,
    pub enable_signup: bool,
    pub merge_accounts_by_email: bool,
}

// Hand-written so a stray `{:?}` — in a log line, a panic message, an
// `expect_err` — cannot print the master key or either password. `FileConfig`
// derives Debug and contains these, so deriving here would leak through it.
impl std::fmt::Debug for OmsSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OmsSection")
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("master_key", &self.master_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl std::fmt::Debug for ServerSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerSection")
            .field("bind_addr", &self.bind_addr)
            .field("admin_password", &self.admin_password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug)]
pub enum ConfigError {
    Parse(String),
    Io(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Parse(m) => write!(f, "{m}"),
            ConfigError::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ConfigError {}

pub fn parse(toml_str: &str) -> Result<FileConfig, ConfigError> {
    toml::from_str(toml_str).map_err(|e| {
        // Deliberately NOT `e.to_string()`: the toml crate renders the offending
        // source line, which prints the secret when the error lands on a password
        // or the master key. Message plus location is enough to fix a typo.
        match e.span() {
            Some(s) => ConfigError::Parse(format!("{} (at bytes {}..{})", e.message(), s.start, s.end)),
            None => ConfigError::Parse(e.message().to_string()),
        }
    })
}

/// The per-user location: `$XDG_CONFIG_HOME/oms/oms.toml`, else
/// `~/.config/oms/oms.toml`. `None` only when neither variable is set.
fn user_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })?;
    Some(base.join("oms").join(DEFAULT_FILENAME))
}

/// Every location searched when `OMS_CONFIG` is unset, in precedence order:
/// the current directory (a checkout, or an install that keeps its config next
/// to where it is started), the per-user location `oms init` writes to, then
/// the machine-wide one.
pub fn search_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from(DEFAULT_FILENAME)];
    paths.extend(user_path());
    paths.push(PathBuf::from(SYSTEM_PATH));
    paths
}

/// `OMS_CONFIG` if set; else the first of `candidates` that exists; else the
/// first candidate, so "not found" still names a concrete path. Split out of
/// `path()` so precedence is testable without touching the real filesystem.
fn resolve(from_env: Option<String>, candidates: &[PathBuf], exists: impl Fn(&Path) -> bool) -> PathBuf {
    if let Some(p) = from_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    candidates
        .iter()
        .find(|p| exists(p))
        .or(candidates.first())
        .cloned()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_FILENAME))
}

/// The config file in effect: `OMS_CONFIG` if set, else the first existing
/// file among `search_paths()`. Searching beyond the current directory is what
/// lets `oms …` work from any directory, under systemd, cron or `sudo`, without
/// every caller having to export a variable first.
pub fn path() -> PathBuf {
    resolve(std::env::var("OMS_CONFIG").ok(), &search_paths(), |p| p.exists())
}

/// Where `oms init` creates a new file: `OMS_CONFIG` if set, else the per-user
/// location, so the result is found again from any directory. Falls back to
/// the current directory only when there is no home to write under.
pub fn init_target() -> PathBuf {
    std::env::var("OMS_CONFIG")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(user_path)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_FILENAME))
}

/// Load the `.env` that sits beside the config file in effect, if any.
///
/// `main` already loads `./.env`; a config found elsewhere (`~/.config/oms`,
/// `/etc/oms`, the `/opt/oms/config` deploy) keeps its `.env` next to it, and
/// that one must be found from any directory too. Variables already set —
/// from the real environment or from `./.env` — win, as with every dotenv load.
pub fn load_env_beside() {
    let p = path_abs();
    if let Some(env) = p.parent().map(|d| d.join(".env")).filter(|e| e.is_file()) {
        let _ = dotenvy::from_path(env);
    }
}

/// Absolute form of `path()`, for messages that might be read after the process
/// working directory has changed (a systemd unit, a different terminal tab) — a
/// bare relative path in an error message gives no way to tell which `oms.toml`
/// was actually searched for. Falls back to the relative path if the CWD cannot
/// be read, which beats failing the message entirely over it.
pub fn path_abs() -> PathBuf {
    absolute(path())
}

/// `p` joined onto the current directory when it is relative.
pub fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        return p;
    }
    std::env::current_dir().map(|cwd| cwd.join(&p)).unwrap_or(p)
}

static LOADED: OnceLock<Option<FileConfig>> = OnceLock::new();

/// Read and cache the file. Absent is `None` — running without one is valid.
///
/// A file that exists but does not parse is fatal: it means the operator wrote
/// something they believe is in effect. Silently ignoring it could point the
/// server at a different database than they intended. Same for any other read
/// failure (e.g. permission denied) on a file that does exist — it may hold the
/// master key, so falling back to defaults silently is not an option.
pub fn load() -> Option<&'static FileConfig> {
    LOADED
        .get_or_init(|| {
            let p = path();
            match std::fs::read_to_string(&p) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => {
                    eprintln!("error: cannot read {}: {e}", p.display());
                    std::process::exit(1);
                }
                Ok(text) => match parse(&text) {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        eprintln!("error: {} is not valid: {e}", p.display());
                        std::process::exit(1);
                    }
                },
            }
        })
        .as_ref()
}

/// The public URL: `OMS_PUBLIC_BASE_URL` (trimmed, if not blank) wins over the
/// file's `[auth].public_base_url`. Containers set it without an `oms.toml`.
fn public_base_url_from(env: Option<&str>, file: Option<String>) -> Option<String> {
    match env.map(str::trim) {
        Some(v) if !v.is_empty() => Some(v.to_string()),
        _ => file,
    }
}

impl FileConfig {
    /// The FIX acceptor's settings, or `None` when it is not configured.
    /// Incomplete counts as absent, like `oidc()`.
    pub fn fix_acceptor(&self) -> Option<FixAcceptorSettings> {
        let s = &self.fix_acceptor;
        Some(FixAcceptorSettings {
            port: s.port?,
            certificate: s.certificate.clone()?,
            private_key: s.private_key.clone()?,
        })
    }

    /// The OIDC settings, or `None` when login is not configured.
    ///
    /// Incomplete is treated as absent on purpose: a half-filled block would
    /// otherwise produce a login flow that cannot complete, and a 404 is a far
    /// clearer signal than a redirect into a broken exchange.
    pub fn oidc(&self) -> Option<OidcSettings> {
        let s = &self.auth.oidc;
        let (issuer, client_id) = (s.issuer.clone()?, s.client_id.clone()?);
        let public_base_url = self.auth_settings().public_base_url?;

        Some(OidcSettings {
            issuer,
            client_id,
            public_base_url,
            scopes: s.scopes.clone().unwrap_or_else(|| {
                vec!["openid".into(), "profile".into(), "email".into()]
            }),
            required_claim: s
                .required_claim
                .clone()
                .zip(s.required_claim_value.clone()),
            ttl: self.auth_settings().ttl,
            trust_email_verified: s.trust_email_verified,
            require_amr: s.require_amr.clone(),
            enable_signup: s.enable_signup,
            merge_accounts_by_email: s.merge_accounts_by_email,
        })
    }

    /// The `[auth]` settings every sign-in method shares. Deprecated
    /// `[auth.oidc]` spellings (`public_base_url`, the TTLs) are still read as
    /// fallbacks; `warn_deprecated_auth` reports them once at boot.
    pub fn auth_settings(&self) -> AuthSettings {
        let a = &self.auth;
        AuthSettings {
            public_base_url: public_base_url_from(
                std::env::var("OMS_PUBLIC_BASE_URL").ok().as_deref(),
                a.public_base_url.clone().or_else(|| a.oidc.public_base_url.clone()),
            ),
            policy: a.policy,
            local_enabled: a.local.enabled && a.policy != AuthPolicy::SsoOnly,
            require_mfa: a.local.require_mfa,
            enable_signup: a.enable_signup,
            default_user_role: a.default_user_role,
            ttl: crate::sessions::SessionTtl {
                idle: chrono::Duration::minutes(
                    a.session.idle_ttl_minutes.or(a.oidc.idle_ttl_minutes).unwrap_or(30),
                ),
                absolute: chrono::Duration::hours(
                    a.session.absolute_ttl_hours.or(a.oidc.absolute_ttl_hours).unwrap_or(12),
                ),
            },
        }
    }

    /// Logs a warning for each deprecated `[auth.oidc]` key still in use.
    pub fn warn_deprecated_auth(&self) {
        if self.server.admin_password.is_some() {
            tracing::warn!(
                "[server].admin_password is no longer used and is ignored; remove it. \
                 Sign in as a named admin (or admin / admin on a fresh install)"
            );
        }
        let o = &self.auth.oidc;
        if o.public_base_url.is_some() {
            tracing::warn!("[auth.oidc].public_base_url is deprecated; move it to [auth].public_base_url");
        }
        if o.idle_ttl_minutes.is_some() || o.absolute_ttl_hours.is_some() {
            tracing::warn!("[auth.oidc] idle_ttl_minutes/absolute_ttl_hours are deprecated; use [auth.session]");
        }
    }
}

/// Write a new config file, refusing to overwrite one that exists.
///
/// Created with mode 0600 *at open time* rather than chmod-ed afterwards, so
/// there is no window in which the master key sits in a world-readable file.
pub fn write_new(path: &Path, cfg: &FileConfig) -> Result<(), ConfigError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let body = toml::to_string_pretty(cfg).map_err(|e| ConfigError::Parse(e.to_string()))?;
    let header = "# openoms bootstrap configuration.\n\
                  #\n\
                  # Generated by `oms init`. Back this file up: the master key below is the\n\
                  # only thing that can decrypt stored broker credentials.\n\n";

    // create_new fails if the path exists — the check and the create are one
    // atomic operation, so a concurrent `oms init` cannot slip between them.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| ConfigError::Io(format!("could not create {}: {e}", path.display())))?;

    // A failed write must not leave a comment-only file behind: that parses as
    // valid empty TOML, so the master key would vanish silently, and create_new
    // would then refuse the retry. Remove what we made and report the failure.
    if let Err(e) = f.write_all(header.as_bytes()).and_then(|_| f.write_all(body.as_bytes())) {
        let _ = std::fs::remove_file(path);
        return Err(ConfigError::Io(format!("could not write {}: {e}", path.display())));
    }
    Ok(())
}

/// The master key, on the usual env-over-file tiers.
///
/// Three-way return on purpose. `None` means no key is configured, which is
/// normal for an install that has never stored a credential. `Some(Err(_))` means
/// one was configured and is unusable — a typo must never be mistaken for
/// "absent", because absent is survivable and a wrong key is not.
pub fn master_key(
    file: Option<&FileConfig>,
) -> Option<Result<crate::secrets::MasterKey, crate::secrets::SecretError>> {
    std::env::var("OMS_MASTER_KEY")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| file.and_then(|f| f.oms.master_key.clone()))
        .filter(|v| !v.is_empty())
        .map(|raw| crate::secrets::parse_master_key(&raw))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_fix_acceptor_needs_port_certificate_and_key() {
        let full = super::parse("[fix_acceptor]\nport = 9878\ncertificate = \"c.pem\"\nprivate_key = \"k.pem\"\n").unwrap();
        assert_eq!(full.fix_acceptor().map(|s| s.port), Some(9878));
        let partial = super::parse("[fix_acceptor]\nport = 9878\n").unwrap();
        assert!(partial.fix_acceptor().is_none());
        assert!(super::parse("").unwrap().fix_acceptor().is_none());
    }

    #[test]
    fn the_risk_free_rate_comes_from_the_environment_then_the_file() {
        assert_eq!(super::rate_from(Some("0.05"), Some(0.03)), 0.05);
        assert_eq!(super::rate_from(Some("five"), Some(0.03)), 0.03);
        assert_eq!(super::rate_from(None, Some(7.0)), super::DEFAULT_RISK_FREE_RATE);
        assert_eq!(super::rate_from(None, None), 0.04);
        let parsed = super::parse("[options]\nrisk_free_rate = 0.045\n").unwrap();
        assert_eq!(parsed.options.risk_free_rate, Some(0.045));
    }

    use super::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn paths(v: &[&str]) -> Vec<PathBuf> {
        v.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn oms_config_wins_even_when_it_does_not_exist() {
        let c = paths(&["oms.toml", "/home/me/.config/oms/oms.toml"]);
        assert_eq!(resolve(Some("/srv/x.toml".into()), &c, |_| true), PathBuf::from("/srv/x.toml"));
    }

    #[test]
    fn the_first_existing_location_is_used() {
        let c = paths(&["oms.toml", "/home/me/.config/oms/oms.toml", SYSTEM_PATH]);
        let only = |want: &'static str| move |p: &Path| p == Path::new(want);
        assert_eq!(resolve(None, &c, only(SYSTEM_PATH)), PathBuf::from(SYSTEM_PATH));
        assert_eq!(
            resolve(None, &c, only("/home/me/.config/oms/oms.toml")),
            PathBuf::from("/home/me/.config/oms/oms.toml")
        );
        // The current directory beats both: an existing checkout keeps working.
        assert_eq!(resolve(None, &c, |_| true), PathBuf::from("oms.toml"));
    }

    #[test]
    fn nothing_found_names_the_current_directory() {
        let c = paths(&["oms.toml", "/home/me/.config/oms/oms.toml", SYSTEM_PATH]);
        assert_eq!(resolve(Some(String::new()), &c, |_| false), PathBuf::from("oms.toml"));
    }

    #[test]
    fn the_user_location_follows_xdg_then_home() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (xdg, home) = (std::env::var_os("XDG_CONFIG_HOME"), std::env::var_os("HOME"));
        std::env::set_var("HOME", "/home/me");
        std::env::remove_var("XDG_CONFIG_HOME");
        assert_eq!(user_path(), Some(PathBuf::from("/home/me/.config/oms/oms.toml")));
        std::env::set_var("XDG_CONFIG_HOME", "/xdg");
        assert_eq!(user_path(), Some(PathBuf::from("/xdg/oms/oms.toml")));
        match xdg { Some(v) => std::env::set_var("XDG_CONFIG_HOME", v), None => std::env::remove_var("XDG_CONFIG_HOME") }
        match home { Some(v) => std::env::set_var("HOME", v), None => std::env::remove_var("HOME") }
    }

    /// Every field is optional: a partial file must parse, because the missing
    /// pieces fall through to env or the built-in defaults.
    #[test]
    fn parses_a_partial_file() {
        let cfg = parse("[database]\nhost = \"db.internal\"\n").expect("parse");
        assert_eq!(cfg.database.host.as_deref(), Some("db.internal"));
        assert_eq!(cfg.database.port, None);
        assert_eq!(cfg.oms.password, None);
    }

    /// An entirely empty file is legal and yields all-None.
    #[test]
    fn parses_an_empty_file() {
        let cfg = parse("").expect("parse");
        assert_eq!(cfg.database.host, None);
        assert_eq!(cfg.server.bind_addr, None);
    }

    #[test]
    fn parses_a_full_file() {
        let cfg = parse(
            r#"
[database]
host = "localhost"
port = 5432
username = "postgres"
database = "ods"

[oms]
password = "role-pw"
master_key = "base64:AAAA"

[server]
bind_addr = "0.0.0.0:3001"
admin_password = "admin-pw"
"#,
        )
        .expect("parse");
        assert_eq!(cfg.database.port, Some(5432));
        assert_eq!(cfg.oms.master_key.as_deref(), Some("base64:AAAA"));
        assert_eq!(cfg.server.bind_addr.as_deref(), Some("0.0.0.0:3001"));
        assert_eq!(cfg.server.admin_password.as_deref(), Some("admin-pw"));
    }

    /// A malformed file must be a clear error, never a silent empty config —
    /// silently ignoring a typo would connect to the wrong server.
    #[test]
    fn rejects_malformed_toml() {
        let err = parse("[database\nhost = ").expect_err("should not parse");
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    /// An unknown key is a typo, and typos in a config file that selects a
    /// database must not pass silently.
    #[test]
    fn rejects_unknown_keys() {
        let err = parse("[database]\nhsot = \"typo\"\n").expect_err("should not parse");
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    /// `{:?}` on the config must never print the master key or a password. A
    /// panic message or a stray log line is the classic way secrets escape.
    #[test]
    fn debug_output_redacts_every_secret() {
        let cfg = parse(
            "[oms]\npassword = \"role-pw\"\nmaster_key = \"base64:KEYKEYKEY\"\n\
             [server]\nadmin_password = \"admin-pw\"\n",
        )
        .expect("parse");
        let rendered = format!("{cfg:?}");
        for secret in ["role-pw", "base64:KEYKEYKEY", "admin-pw"] {
            assert!(!rendered.contains(secret), "{secret} leaked into {rendered}");
        }
    }

    /// A syntax error on the line carrying a secret must not echo that secret
    /// back in the error string — `toml::de::Error`'s `Display` renders the
    /// offending source line, so `parse` must build the message from
    /// `.message()`/`.span()` only, never `.to_string()`.
    #[test]
    fn parse_error_does_not_echo_a_broken_secret_line() {
        let err = parse("[oms]\nmaster_key = \"base64:SUPERSECRETKEY\n")
            .expect_err("should not parse");
        let rendered = err.to_string();
        assert!(!rendered.contains("SUPERSECRETKEY"), "leaked into {rendered}");
        assert!(!rendered.contains("base64:SUPERSECRETKEY"), "leaked into {rendered}");
    }

    use std::os::unix::fs::PermissionsExt;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("oms-cfg-test-{}-{}", std::process::id(), name));
        p
    }

    /// The file holds a master key and a role password: group- and world-readable
    /// would leak both to every account on the machine.
    #[test]
    fn writes_with_owner_only_permissions() {
        let p = temp_path("perms.toml");
        let _ = std::fs::remove_file(&p);
        write_new(&p, &FileConfig::default()).expect("write");

        let mode = std::fs::metadata(&p).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "mode was {:o}", mode & 0o777);
        std::fs::remove_file(&p).ok();
    }

    /// An all-None config serializes and deserializes correctly. The
    /// skip_serializing_if = "Option::is_none" annotation means an empty config
    /// writes as just a comment header and produces valid empty TOML.
    #[test]
    fn an_empty_config_round_trips() {
        let p = temp_path("empty.toml");
        let _ = std::fs::remove_file(&p);

        write_new(&p, &FileConfig::default()).expect("write");

        let back = parse(&std::fs::read_to_string(&p).expect("read")).expect("parse");
        assert_eq!(back.database.host, None);
        assert_eq!(back.oms.master_key, None);
        assert_eq!(back.server.bind_addr, None);
        std::fs::remove_file(&p).ok();
    }

    /// Round-trip: what we write must be what we read back.
    #[test]
    fn written_file_parses_back_identically() {
        let p = temp_path("roundtrip.toml");
        let _ = std::fs::remove_file(&p);

        let mut cfg = FileConfig::default();
        cfg.database.host = Some("db.internal".into());
        cfg.database.port = Some(6543);
        cfg.oms.password = Some("role-pw".into());
        cfg.oms.master_key = Some("base64:AAAA".into());
        write_new(&p, &cfg).expect("write");

        let back = parse(&std::fs::read_to_string(&p).expect("read")).expect("parse");
        assert_eq!(back.database.host.as_deref(), Some("db.internal"));
        assert_eq!(back.database.port, Some(6543));
        assert_eq!(back.oms.password.as_deref(), Some("role-pw"));
        assert_eq!(back.oms.master_key.as_deref(), Some("base64:AAAA"));
        std::fs::remove_file(&p).ok();
    }

    /// Refuse to clobber. The existing file may hold the only copy of a master
    /// key, and overwriting it destroys every stored credential.
    #[test]
    fn refuses_to_overwrite_an_existing_file() {
        let p = temp_path("exists.toml");
        std::fs::write(&p, "# already here\n").expect("seed");

        let err = write_new(&p, &FileConfig::default()).expect_err("must refuse");
        assert!(matches!(err, ConfigError::Io(_)));
        assert_eq!(std::fs::read_to_string(&p).expect("read"), "# already here\n");
        std::fs::remove_file(&p).ok();
    }

    use crate::secrets::{open, seal};

    const ENV_KEY: &str = "base64:AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    const FILE_KEY: &str = "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    /// Seals a probe under `resolved` and checks it opens under `expected` — the only
    /// way to assert which key won without weakening MasterKey's redaction.
    fn resolved_is(resolved: &crate::secrets::MasterKey, expected: &str) -> bool {
        let expected = crate::secrets::parse_master_key(expected).expect("fixture key");
        let sealed = seal(resolved, "probe", b"x");
        open(&expected, "probe", &sealed).map(|p| p == b"x").unwrap_or(false)
    }

    /// The key follows the same env-over-file precedence as everything else, so a
    /// container can inject it without shipping a config file.
    #[test]
    fn master_key_prefers_env_then_file() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // File key wins when env is unset.
        let file = parse(
            "[oms]\nmaster_key = \"base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"\n",
        )
        .expect("parse");
        let result_file_only = master_key(Some(&file)).expect("configured").expect("valid");
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(resolved_is(&result_file_only, FILE_KEY), "file key should win when env unset");

        // Env key wins when both are set.
        std::env::set_var("OMS_MASTER_KEY", ENV_KEY);
        let result_both = master_key(Some(&file)).expect("configured").expect("valid");
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(resolved_is(&result_both, ENV_KEY), "env key should win when both present");
    }

    /// Empty env variable falls through to the file key.
    #[test]
    fn master_key_empty_env_falls_back_to_file() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let file = parse(
            "[oms]\nmaster_key = \"base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"\n",
        )
        .expect("parse");
        std::env::set_var("OMS_MASTER_KEY", "");
        let result = master_key(Some(&file)).expect("configured").expect("valid");
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(resolved_is(&result, FILE_KEY), "empty env should fall back to file");
    }

    /// Invalid env key with valid file key produces an error, never silently falling back.
    #[test]
    fn master_key_invalid_env_does_not_fall_back_to_file() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let file = parse(
            "[oms]\nmaster_key = \"base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\"\n",
        )
        .expect("parse");
        std::env::set_var("OMS_MASTER_KEY", "base64:INVALID");
        let result = master_key(Some(&file)).expect("configured");
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(result.is_err(), "invalid env should error, not fall back to file");
    }

    /// Nothing configured is not an error — an install with no credentials yet is
    /// perfectly valid. The caller decides whether that is fatal.
    #[test]
    fn master_key_absent_is_none_not_an_error() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("OMS_MASTER_KEY");
        let result_none = master_key(None);
        let result_default = master_key(Some(&FileConfig::default()));
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(result_none.is_none());
        assert!(result_default.is_none());
    }

    /// A configured but unusable key must surface as an error, never as "absent" —
    /// silently treating a typo'd key as "no credentials" would look like data loss.
    #[test]
    fn master_key_present_but_invalid_is_an_error() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let file = parse("[oms]\nmaster_key = \"base64:AAAA\"\n").expect("parse");
        let result = master_key(Some(&file)).expect("configured");
        std::env::remove_var("OMS_MASTER_KEY");
        assert!(result.is_err());
    }

    #[test]
    fn no_oidc_block_means_no_oidc() {
        let cfg: FileConfig = toml::from_str("[server]\nbind_addr = \"localhost:3001\"\n").unwrap();

        assert!(cfg.oidc().is_none(), "absent configuration must not half-enable login");
    }

    #[test]
    fn public_base_url_env_overrides_the_file() {
        assert_eq!(
            public_base_url_from(Some("https://oms.example.com"), Some("https://old.example".into())).as_deref(),
            Some("https://oms.example.com")
        );
    }

    #[test]
    fn public_base_url_env_empty_or_blank_is_ignored() {
        assert_eq!(public_base_url_from(Some(""), Some("https://f".into())).as_deref(), Some("https://f"));
        assert_eq!(public_base_url_from(Some("   "), None), None);
    }

    #[test]
    fn public_base_url_env_is_trimmed() {
        assert_eq!(public_base_url_from(Some(" https://x/ "), None).as_deref(), Some("https://x/"));
    }

    #[test]
    fn no_env_keeps_the_file_value() {
        assert_eq!(public_base_url_from(None, Some("https://f".into())).as_deref(), Some("https://f"));
    }

    #[test]
    fn auth_section_parses_with_defaults() {
        let cfg: FileConfig = toml::from_str("[server]\nbind_addr = \"localhost:3001\"\n").unwrap();
        let a = cfg.auth_settings();
        assert_eq!(a.policy, AuthPolicy::LocalAndSso);
        assert!(a.local_enabled);
        assert!(a.public_base_url.is_none());
        assert_eq!(a.ttl.idle, chrono::Duration::minutes(30));
        assert_eq!(a.ttl.absolute, chrono::Duration::hours(12));

        let cfg: FileConfig = toml::from_str(
            r#"
            [auth]
            public_base_url = "https://oms.example.com"
            policy = "sso_only"
            [auth.local]
            enabled = false
            [auth.session]
            idle_ttl_minutes = 5
            absolute_ttl_hours = 2
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            trust_email_verified = false
            require_amr = ["mfa"]
            "#,
        )
        .unwrap();
        let a = cfg.auth_settings();
        assert_eq!(a.policy, AuthPolicy::SsoOnly);
        assert!(!a.local_enabled);
        assert_eq!(a.public_base_url.as_deref(), Some("https://oms.example.com"));
        assert_eq!(a.ttl.idle, chrono::Duration::minutes(5));
        assert_eq!(a.ttl.absolute, chrono::Duration::hours(2));
        let o = cfg.oidc().expect("[auth].public_base_url completes the block");
        assert_eq!(o.public_base_url, "https://oms.example.com");
        assert!(!o.trust_email_verified);
        assert_eq!(o.require_amr, vec!["mfa"]);

        let d: FileConfig = toml::from_str(
            "[auth.oidc]\nissuer = \"https://i\"\nclient_id = \"oms\"\npublic_base_url = \"https://x\"\n",
        )
        .unwrap();
        let o = d.oidc().unwrap();
        assert!(o.trust_email_verified);
        assert!(o.require_amr.is_empty());
    }

    #[test]
    fn legacy_oidc_public_base_url_still_used() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://legacy.example.com"
            idle_ttl_minutes = 7
            "#,
        )
        .unwrap();
        let a = cfg.auth_settings();
        assert_eq!(a.public_base_url.as_deref(), Some("https://legacy.example.com"));
        assert_eq!(a.ttl.idle, chrono::Duration::minutes(7));
        assert_eq!(cfg.oidc().unwrap().public_base_url, "https://legacy.example.com");

        // The new location wins when both are present.
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth]
            public_base_url = "https://new.example.com"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://legacy.example.com"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.auth_settings().public_base_url.as_deref(), Some("https://new.example.com"));
    }

    #[test]
    fn old_oms_toml_with_server_admin_password_still_parses() {
        let cfg: FileConfig = toml::from_str(
            "[server]\nbind_addr = \"localhost:3001\"\nadmin_password = \"x\"\n",
        )
        .unwrap();
        assert!(cfg.auth_settings().local_enabled);
    }

    #[test]
    fn signup_defaults_follow_open_webui() {
        let a = FileConfig::default().auth_settings();
        assert!(a.enable_signup);
        assert_eq!(a.default_user_role, DefaultUserRole::Pending);
        let cfg: FileConfig =
            toml::from_str("[auth]\nenable_signup = false\ndefault_user_role = \"user\"\n").unwrap();
        let a = cfg.auth_settings();
        assert!(!a.enable_signup);
        assert_eq!(a.default_user_role, DefaultUserRole::User);
        let cfg: FileConfig = toml::from_str(
            "[auth.oidc]\nissuer = \"https://id.example.com\"\nclient_id = \"c\"\npublic_base_url = \"https://oms.example.com\"\n",
        )
        .unwrap();
        let o = cfg.oidc().unwrap();
        assert!(!o.enable_signup && !o.merge_accounts_by_email);
    }

    #[test]
    fn require_mfa_is_off_by_default_and_can_be_switched_on() {
        assert!(!FileConfig::default().auth_settings().require_mfa);
        let cfg: FileConfig = toml::from_str("[auth.local]\nrequire_mfa = true\n").unwrap();
        let a = cfg.auth_settings();
        assert!(a.require_mfa && a.local_enabled);
    }

    #[test]
    fn a_complete_block_produces_settings_with_defaults_filled_in() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://oms.example.com"
            "#,
        )
        .unwrap();

        let settings = cfg.oidc().expect("settings");
        assert_eq!(settings.issuer, "https://id.example.com");
        assert_eq!(settings.scopes, vec!["openid", "profile", "email"]);
        assert_eq!(settings.ttl.idle, chrono::Duration::minutes(30));
        assert_eq!(settings.ttl.absolute, chrono::Duration::hours(12));
        assert!(settings.required_claim.is_none());
    }

    #[test]
    fn an_incomplete_block_is_refused_rather_than_half_applied() {
        let cfg: FileConfig = toml::from_str(
            "[auth.oidc]\nissuer = \"https://id.example.com\"\n",
        )
        .unwrap();

        assert!(cfg.oidc().is_none(), "issuer without client_id cannot log anyone in");
    }

    #[test]
    fn missing_client_id_is_caught() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            public_base_url = "https://oms.example.com"
            "#,
        )
        .unwrap();

        assert!(cfg.oidc().is_none(), "missing client_id must refuse the config");
    }

    #[test]
    fn missing_public_base_url_is_caught() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            "#,
        )
        .unwrap();

        assert!(cfg.oidc().is_none(), "missing public_base_url must refuse the config");
    }

    #[test]
    fn a_claim_gate_needs_both_halves_to_bind() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://oms.example.com"
            required_claim = "groups"
            required_claim_value = "traders"
            "#,
        )
        .unwrap();

        let settings = cfg.oidc().expect("settings");
        assert_eq!(settings.required_claim, Some(("groups".into(), "traders".into())));
    }

    #[test]
    fn claim_gate_without_value_does_not_bind() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://oms.example.com"
            required_claim = "groups"
            "#,
        )
        .unwrap();

        let settings = cfg.oidc().expect("settings");
        assert!(settings.required_claim.is_none(), "claim gate needs both claim and value");
    }

    #[test]
    fn claim_gate_without_claim_does_not_bind() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://oms.example.com"
            required_claim_value = "traders"
            "#,
        )
        .unwrap();

        let settings = cfg.oidc().expect("settings");
        assert!(settings.required_claim.is_none(), "claim gate needs both claim and value");
    }

    #[test]
    fn ttls_are_overridable() {
        let cfg: FileConfig = toml::from_str(
            r#"
            [auth.oidc]
            issuer = "https://id.example.com"
            client_id = "oms"
            public_base_url = "https://oms.example.com"
            idle_ttl_minutes = 15
            absolute_ttl_hours = 8
            "#,
        )
        .unwrap();

        let settings = cfg.oidc().expect("settings");
        assert_eq!(settings.ttl.idle, chrono::Duration::minutes(15));
        assert_eq!(settings.ttl.absolute, chrono::Duration::hours(8));
    }
}
