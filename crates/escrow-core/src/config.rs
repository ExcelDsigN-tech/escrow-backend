//! Typed configuration. This is the only place that knows the environment's shape; it validates
//! everything up front and reports every problem at once, so a bad deploy fails at start, not at 3 a.m.
//! Variable names match the TypeScript API, so an existing `.env` keeps working.

use regex::Regex;
use std::{collections::HashMap, fmt, str::FromStr};

/// Duration of a worker job lease in seconds; AI request timeouts must stay below this.
pub const JOB_LEASE_SECS: u64 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    Testnet,
    Mainnet,
    Local,
}

impl FromStr for Network {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "testnet" => Ok(Self::Testnet),
            "mainnet" => Ok(Self::Mainnet),
            "local" => Ok(Self::Local),
            _ => Err(()),
        }
    }
}

#[derive(Clone)]
pub struct GithubAppConfig {
    pub app_id: String,
    pub slug: String,
    pub private_key: String,
    pub client_id: String,
    pub client_secret: String,
}

/// Secrets never appear in `Debug` output, so a stray `{:?}` cannot leak them into logs.
impl fmt::Debug for GithubAppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubAppConfig").field("app_id", &self.app_id).field("slug", &self.slug).finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct Config {
    pub log_level: String,
    pub port: u16,
    pub database_url: String,
    pub network: Network,
    pub rpc_url: String,
    pub network_passphrase: String,
    pub contract_id: String,
    pub api_public_url: String,
    pub web_public_url: String,
    pub session_secret: String,
    pub csrf_secret: String,
    pub webhook_secret: String,
    pub github: Option<GithubAppConfig>,
    pub admin_github_ids: Vec<i64>,
    pub anthropic_api_key: Option<String>,
    pub ai_model: String,
    pub ai_timeout_secs: u64,
    pub ai_max_per_pr_per_day: u32,
    pub ai_max_per_repo_per_day: u32,
    /// `basic` lets the reviewer read a few repository files beyond the diff
    pub ai_repo_context: bool,
    /// Price in USD per million input tokens
    pub ai_price_input_per_mtok: f64,
    /// Price in USD per million output tokens
    pub ai_price_output_per_mtok: f64,
    /// Daily spend limit in USD
    pub ai_daily_budget_usd: Option<f64>,
    /// Monthly spend limit in USD
    pub ai_monthly_budget_usd: Option<f64>,
    pub explorer_tx_template: String,
    pub relayer_secret: Option<String>,
    /// extra channel accounts that source relayer releases (empty = the relayer is its own source)
    pub relayer_channel_secrets: Vec<String>,
    pub relayer_min_xlm_alert: f64,
    pub alert_webhook_url: Option<String>,
    pub token_usdc: String,
    pub token_xlm: String,
    /// per-bounty limits in whole tokens (the contract enforces its own, authoritative ones)
    pub token_min: i128,
    pub token_max: i128,
    pub min_days: u32,
    pub max_days: u32,
    pub indexer_interval_secs: u64,
    pub indexer_lookback_ledgers: u32,
    pub review_debounce_secs: u64,
    /// believe `X-Forwarded-For` (only when behind a reverse proxy you control)
    pub trust_proxy: bool,
    /// when set, `/metrics` requires `Authorization: Bearer <token>`
    pub metrics_token: Option<String>,
    pub indexer_start_ledger: Option<u32>,
    pub db_max_connections: u32,
    pub worker_concurrency: usize,
    /// How often refund reminders go out, in seconds
    pub reminder_interval_secs: u64,
    /// How often alert conditions are checked, in seconds
    pub alert_interval_secs: u64,
    /// How often expired sessions, old jobs and old rate-limit windows are cleaned up, in seconds
    pub housekeeping_interval_secs: u64,
    /// `RATE_LIMIT_STORE=postgres`: request budgets are counted in Postgres and shared by every API instance
    pub shared_rate_limits: bool,
    /// `local` (default) or `vault`: where the relayer's Ed25519 signatures come from
    pub relayer_signer: String,
    pub vault_addr: Option<String>,
    pub vault_transit_key: Option<String>,
    /// Vault token (never printed; `Debug` omits it)
    pub vault_token: Option<String>,
    /// Optional AppRole credentials; used to mint a token when `vault_token` is absent
    pub vault_role_id: Option<String>,
    pub vault_secret_id: Option<String>,
    /// Cap on the transaction inclusion fee in stroops
    pub tx_inclusion_fee_cap: u32,
    /// AI prompt size limits (chars), each validated against fixed min/max bounds
    pub ai_max_diff_chars: usize,
    pub ai_max_pr_body_chars: usize,
    pub ai_max_issue_chars: usize,
    pub ai_max_context_chars: usize,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("network", &self.network)
            .field("rpc_url", &self.rpc_url)
            .field("contract_id", &self.contract_id)
            .field("port", &self.port)
            .field("github", &self.github)
            .field("relayer", &self.relayer_secret.as_ref().map(|_| "<set>"))
            .field("ai", &self.anthropic_api_key.as_ref().map(|_| "<set>"))
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct ConfigError(pub Vec<String>);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Invalid environment:")?;
        for l in &self.0 {
            writeln!(f, "  {l}")?;
        }
        Ok(())
    }
}
impl std::error::Error for ConfigError {}

struct Reader<'a> {
    env: &'a HashMap<String, String>,
    errors: Vec<String>,
}

impl<'a> Reader<'a> {
    fn raw(&self, k: &str) -> Option<&'a str> {
        self.env.get(k).map(String::as_str).map(str::trim).filter(|v| !v.is_empty())
    }
    fn required(&mut self, k: &str) -> String {
        match self.raw(k) {
            Some(v) => v.to_string(),
            None => {
                self.errors.push(format!("{k}: required"));
                String::new()
            }
        }
    }
    fn string(&self, k: &str, default: &str) -> String {
        self.raw(k).unwrap_or(default).to_string()
    }
    fn optional(&self, k: &str) -> Option<String> {
        self.raw(k).map(str::to_string)
    }
    fn number<T: FromStr>(&mut self, k: &str, default: T) -> T {
        match self.raw(k) {
            None => default,
            Some(v) => v.parse().unwrap_or_else(|_| {
                self.errors.push(format!("{k}: `{v}` is not a valid number"));
                default
            }),
        }
    }
    fn bounded_usize(&mut self, k: &str, default: usize, min: usize, max: usize) -> usize {
        let v: usize = self.number(k, default);
        if v < min || v > max {
            self.errors.push(format!("{k}: must be between {min} and {max}"));
            default
        } else {
            v
        }
    }
    /// A whole number of seconds that must lie in `min..=max`. Zero is always refused, with its own message.
    fn secs_between(&mut self, k: &str, default: u64, min: u64, max: u64) -> u64 {
        let v: u64 = self.number(k, default);
        if v == 0 {
            self.errors.push(format!("{k}: must not be zero (use between {min} and {max} seconds)"));
            default
        } else if v < min || v > max {
            self.errors.push(format!("{k}: must be between {min} and {max} seconds"));
            default
        } else {
            v
        }
    }
    fn url(&mut self, k: &str, default: Option<&str>) -> String {
        let v = match (self.raw(k), default) {
            (Some(v), _) => v.to_string(),
            (None, Some(d)) => d.to_string(),
            (None, None) => {
                self.errors.push(format!("{k}: required"));
                return String::new();
            }
        };
        if !(v.starts_with("http://") || v.starts_with("https://")) {
            self.errors.push(format!("{k}: must be an http(s) URL"));
        }
        v.trim_end_matches('/').to_string()
    }
    fn secret_min(&mut self, k: &str, min: usize) -> String {
        let v = self.required(k);
        if !v.is_empty() && v.len() < min {
            self.errors.push(format!("{k}: must be at least {min} characters"));
        }
        v
    }
    fn matches(&mut self, k: &str, re: &Regex, what: &str) -> Option<String> {
        let v = self.raw(k)?;
        if re.is_match(v) {
            Some(v.to_string())
        } else {
            self.errors.push(format!("{k}: {what}"));
            None
        }
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_map(&std::env::vars().collect())
    }

    pub fn from_map(env: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let mut r = Reader { env, errors: vec![] };
        let strkey_c = Regex::new(r"^C[A-Z2-7]{55}$").unwrap();
        let strkey_s = Regex::new(r"^S[A-Z2-7]{55}$").unwrap();
        let digits_list = Regex::new(r"^\d+(,\d+)*$").unwrap();
        let digits = Regex::new(r"^\d+$").unwrap();

        let network = match r.string("STELLAR_NETWORK", "testnet").parse::<Network>() {
            Ok(n) => n,
            Err(()) => {
                r.errors.push("STELLAR_NETWORK: must be testnet, mainnet or local".into());
                Network::Testnet
            }
        };
        let contract_id = r.required("BOUNTY_CONTRACT_ID");
        if !contract_id.is_empty() && !strkey_c.is_match(&contract_id) {
            r.errors.push("BOUNTY_CONTRACT_ID: must be a Soroban contract id (C…, 56 characters)".into());
        }

        let app_id = r.matches("GITHUB_APP_ID", &digits, "must be numeric");
        let slug = r.optional("GITHUB_APP_SLUG");
        let key = r.optional("GITHUB_APP_PRIVATE_KEY");
        if let Some(k) = &key
            && !k.contains("PRIVATE KEY")
        {
            r.errors.push("GITHUB_APP_PRIVATE_KEY: must be a PEM private key".into());
        }
        let client_id = r.optional("GITHUB_CLIENT_ID");
        let client_secret = r.optional("GITHUB_CLIENT_SECRET");
        let set = [app_id.is_some(), slug.is_some(), key.is_some(), client_id.is_some(), client_secret.is_some()];
        let github = match set.iter().filter(|x| **x).count() {
            0 => None,
            5 => Some(GithubAppConfig {
                app_id: app_id.unwrap(),
                slug: slug.unwrap(),
                private_key: key.unwrap(),
                client_id: client_id.unwrap(),
                client_secret: client_secret.unwrap(),
            }),
            _ => {
                r.errors.push("GITHUB_APP_ID: set all five GitHub App variables (APP_ID, APP_SLUG, APP_PRIVATE_KEY, CLIENT_ID, CLIENT_SECRET) or none".into());
                None
            }
        };

        let relayer_secret = r.matches("RELAYER_SECRET", &strkey_s, "must be a Stellar secret key (S…, 56 characters)");
        if network == Network::Mainnet && relayer_secret.is_some() {
            r.errors.push("RELAYER_SECRET: must not be used on mainnet; use a KMS-backed signer".into());
        }

        let relayer_channel_secrets: Vec<String> = r
            .optional("RELAYER_CHANNEL_SECRETS")
            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default();
        if relayer_channel_secrets.iter().any(|s| !strkey_s.is_match(s)) {
            r.errors.push("RELAYER_CHANNEL_SECRETS: every entry must be a Stellar secret key (S…, 56 characters)".into());
        }
        if !relayer_channel_secrets.is_empty() && (relayer_secret.is_none() || network == Network::Mainnet) {
            r.errors.push("RELAYER_CHANNEL_SECRETS: needs RELAYER_SECRET, and is not supported on mainnet yet".into());
        }

        let shared_rate_limits = match r.string("RATE_LIMIT_STORE", "memory").as_str() {
            "postgres" => true,
            "memory" => false,
            _ => {
                r.errors.push("RATE_LIMIT_STORE: must be `memory` or `postgres`".into());
                false
            }
        };

        let relayer_signer = r.string("RELAYER_SIGNER", "local");
        let vault_addr = r.optional("VAULT_ADDR");
        let vault_transit_key = r.optional("VAULT_TRANSIT_KEY");
        let vault_token = r.optional("VAULT_TOKEN");
        let vault_role_id = r.optional("VAULT_ROLE_ID");
        let vault_secret_id = r.optional("VAULT_SECRET_ID");
        match relayer_signer.as_str() {
            "local" => {}
            "vault" => {
                let has_token = vault_token.is_some();
                let has_approle = vault_role_id.is_some() && vault_secret_id.is_some();
                if vault_addr.is_none() || vault_transit_key.is_none() || (!has_token && !has_approle) {
                    r.errors.push(
                        "RELAYER_SIGNER=vault: needs VAULT_ADDR, VAULT_TRANSIT_KEY and either VAULT_TOKEN or VAULT_ROLE_ID+VAULT_SECRET_ID"
                            .into(),
                    );
                }
                if vault_role_id.is_some() != vault_secret_id.is_some() {
                    r.errors.push("VAULT_ROLE_ID/VAULT_SECRET_ID: set both or neither".into());
                }
                if relayer_secret.is_some() {
                    r.errors.push("RELAYER_SIGNER=vault: remove RELAYER_SECRET, the key stays in Vault".into());
                }
            }
            _ => r.errors.push("RELAYER_SIGNER: must be `local` or `vault`".into()),
        }

        let ai_repo_context_mode = r.string("AI_REPO_CONTEXT", "off");
        let ai_repo_context = match ai_repo_context_mode.as_str() {
            "basic" => true,
            "off" => false,
            _ => {
                r.errors.push("AI_REPO_CONTEXT: must be `off` or `basic`".into());
                false
            }
        };

        let admin_github_ids = r
            .matches("ADMIN_GITHUB_IDS", &digits_list, "comma-separated numeric GitHub ids")
            .map(|v| v.split(',').filter_map(|x| x.parse().ok()).collect())
            .unwrap_or_default();
        let anthropic_api_key = r.optional("ANTHROPIC_API_KEY");
        if anthropic_api_key.as_deref().is_some_and(|k| k.len() < 10) {
            r.errors.push("ANTHROPIC_API_KEY: looks too short".into());
        }

        // Testnet has a well-known public RPC. Mainnet has none we would vouch for: choose a provider on purpose.
        let default_rpc = match network {
            Network::Mainnet => None,
            _ => Some("https://soroban-testnet.stellar.org"),
        };
        let default_pass = match network {
            Network::Mainnet => "Public Global Stellar Network ; September 2015",
            Network::Local => "Standalone Network ; February 2017",
            Network::Testnet => "Test SDF Network ; September 2015",
        };
        let default_explorer = match network {
            Network::Mainnet => "https://stellar.expert/explorer/public/tx/{hash}",
            _ => "https://stellar.expert/explorer/testnet/tx/{hash}",
        };

        let token_min = r.number("TOKEN_MIN_AMOUNT", 1i128);
        let token_max = r.number("TOKEN_MAX_AMOUNT", 500i128);
        if token_min < 1 || token_max < token_min {
            r.errors.push("TOKEN_MIN_AMOUNT/TOKEN_MAX_AMOUNT: need 1 <= min <= max".into());
        }
        let (min_days, max_days) = (r.number("MIN_DAYS", 1u32), r.number("MAX_DAYS", 90u32));
        if min_days < 1 || max_days < min_days {
            r.errors.push("MIN_DAYS/MAX_DAYS: need 1 <= min <= max".into());
        }
        let ai_timeout_secs = r.number("AI_TIMEOUT_SECS", 120u64);
        if ai_timeout_secs == 0 || ai_timeout_secs >= JOB_LEASE_SECS {
            r.errors.push(format!("AI_TIMEOUT_SECS: must be between 1 and {} (below the {JOB_LEASE_SECS}s job lease)", JOB_LEASE_SECS - 1));
        }

        let ai_price_input = r.number("AI_PRICE_INPUT_PER_MTOK", 3.0f64);
        let ai_price_output = r.number("AI_PRICE_OUTPUT_PER_MTOK", 15.0f64);
        if ai_price_input <= 0.0 || ai_price_output <= 0.0 {
            r.errors.push("AI_PRICE_INPUT_PER_MTOK and AI_PRICE_OUTPUT_PER_MTOK: must be positive".into());
        }

        let ai_max_diff_chars = r.bounded_usize("AI_MAX_DIFF_CHARS", 240_000, 10_000, 2_000_000);
        let ai_max_pr_body_chars = r.bounded_usize("AI_MAX_PR_BODY_CHARS", 4_000, 500, 50_000);
        let ai_max_issue_chars = r.bounded_usize("AI_MAX_ISSUE_CHARS", 8_000, 1_000, 100_000);
        let ai_max_context_chars = r.bounded_usize("AI_MAX_CONTEXT_CHARS", 24_000, 1_000, 200_000);

        let tx_inclusion_fee_cap = r.number("TX_INCLUSION_FEE_CAP", 10_000u32);
        if tx_inclusion_fee_cap < 100 {
            r.errors.push("TX_INCLUSION_FEE_CAP: must be at least 100 stroops".into());
        }

        let reminder_interval_secs = r.secs_between("REMINDER_INTERVAL_SECS", 3_600, 60, 86_400);
        let alert_interval_secs = r.secs_between("ALERT_INTERVAL_SECS", 60, 5, 3_600);
        let housekeeping_interval_secs = r.secs_between("HOUSEKEEPING_INTERVAL_SECS", 21_600, 60, 604_800);

        let cfg = Config {
            log_level: r.string("LOG_LEVEL", "info"),
            port: r.number("PORT", 3001u16),
            database_url: r.required("DATABASE_URL"),
            network,
            rpc_url: r.url("STELLAR_RPC_URL", default_rpc),
            network_passphrase: r.string("STELLAR_NETWORK_PASSPHRASE", default_pass),
            contract_id,
            api_public_url: r.url("API_PUBLIC_URL", Some("http://localhost:3001")),
            web_public_url: r.url("WEB_PUBLIC_URL", Some("http://localhost:3000")),
            session_secret: r.secret_min("SESSION_SECRET", 32),
            csrf_secret: r.secret_min("CSRF_SECRET", 32),
            webhook_secret: r.secret_min("GITHUB_WEBHOOK_SECRET", 8),
            github,
            admin_github_ids,
            anthropic_api_key,
            ai_model: r.string("AI_MODEL", "claude-sonnet-5-5"),
            ai_timeout_secs,
            ai_max_per_pr_per_day: r.number("AI_MAX_REVIEWS_PER_PR_PER_DAY", 5u32),
            ai_max_per_repo_per_day: r.number("AI_MAX_REVIEWS_PER_REPO_PER_DAY", 50u32),
            ai_repo_context,
            ai_price_input_per_mtok: ai_price_input,
            ai_price_output_per_mtok: ai_price_output,
            ai_daily_budget_usd: r.optional("AI_DAILY_BUDGET_USD").and_then(|v| v.parse::<f64>().ok()),
            ai_monthly_budget_usd: r.optional("AI_MONTHLY_BUDGET_USD").and_then(|v| v.parse::<f64>().ok()),
            explorer_tx_template: r.string("EXPLORER_TX_URL_TEMPLATE", default_explorer),
            relayer_secret,
            relayer_channel_secrets,
            relayer_min_xlm_alert: r.number("RELAYER_MIN_XLM_ALERT", 50.0f64),
            alert_webhook_url: r.optional("ALERT_WEBHOOK_URL"),
            token_usdc: r.string("TOKEN_USDC_CONTRACT_ID", ""),
            token_xlm: r.string("TOKEN_XLM_CONTRACT_ID", ""),
            token_min,
            token_max,
            min_days,
            max_days,
            indexer_interval_secs: r.number("INDEXER_INTERVAL_SECS", 5u64),
            indexer_lookback_ledgers: r.number("INDEXER_LOOKBACK_LEDGERS", 1000u32),
            review_debounce_secs: r.number("REVIEW_DEBOUNCE_SECS", 300u64),
            trust_proxy: matches!(r.raw("TRUST_PROXY"), Some("1" | "true")),
            metrics_token: r.optional("METRICS_TOKEN"),
            indexer_start_ledger: r.raw("INDEXER_START_LEDGER").and_then(|v| v.parse().ok()),
            db_max_connections: r.number("DB_MAX_CONNECTIONS", 10u32),
            worker_concurrency: r.number("WORKER_CONCURRENCY", 4usize),
            reminder_interval_secs,
            alert_interval_secs,
            housekeeping_interval_secs,
            shared_rate_limits,
            relayer_signer,
            vault_addr,
            vault_transit_key,
            vault_token,
            vault_role_id,
            vault_secret_id,
            tx_inclusion_fee_cap,
            ai_max_diff_chars,
            ai_max_pr_body_chars,
            ai_max_issue_chars,
            ai_max_context_chars,
        };
        if r.errors.is_empty() { Ok(cfg) } else { Err(ConfigError(r.errors)) }
    }

    /// Whether cookies should carry the `Secure` flag (true when the public API URL is https).
    pub fn secure_cookies(&self) -> bool {
        self.api_public_url.starts_with("https://")
    }

    pub fn symbol_for(&self, token: &str) -> String {
        if !self.token_usdc.is_empty() && token == self.token_usdc {
            "USDC".into()
        } else if !self.token_xlm.is_empty() && token == self.token_xlm {
            "XLM".into()
        } else {
            format!("{}…", &token[..token.len().min(4)])
        }
    }

    pub fn explorer_tx(&self, hash: &str) -> String {
        self.explorer_tx_template.replace("{hash}", hash)
    }

    pub fn is_admin(&self, github_id: i64) -> bool {
        self.admin_github_ids.contains(&github_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTRACT: &str = "CCEKBPYCWKNTXIQLXJHVAF7RYGUZZ6MITA7VVJBOK5BHXUO44ELZ4F4V";

    fn base() -> HashMap<String, String> {
        [
            ("DATABASE_URL", "postgres://u:p@localhost/db"),
            ("BOUNTY_CONTRACT_ID", CONTRACT),
            ("SESSION_SECRET", "s".repeat(32).leak()),
            ("CSRF_SECRET", "c".repeat(32).leak()),
            ("GITHUB_WEBHOOK_SECRET", "whsec-1234"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    fn with(extra: &[(&str, &str)]) -> HashMap<String, String> {
        let mut m = base();
        m.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        m
    }

    #[test]
    fn minimal_environment_gets_sane_defaults() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!(c.port, 3001);
        assert_eq!(c.network, Network::Testnet);
        assert_eq!(c.rpc_url, "https://soroban-testnet.stellar.org");
        assert_eq!(c.network_passphrase, "Test SDF Network ; September 2015");
        assert!(c.github.is_none() && c.relayer_secret.is_none());
        assert_eq!((c.min_days, c.max_days), (1, 90));
        assert!(!c.secure_cookies());
    }

    #[test]
    fn reports_every_problem_at_once() {
        let e = Config::from_map(&HashMap::new()).unwrap_err().to_string();
        for needle in ["DATABASE_URL", "BOUNTY_CONTRACT_ID", "SESSION_SECRET", "CSRF_SECRET", "GITHUB_WEBHOOK_SECRET"] {
            assert!(e.contains(needle), "missing {needle} in:\n{e}");
        }
    }

    #[test]
    fn github_variables_are_all_or_none() {
        let e = Config::from_map(&with(&[("GITHUB_APP_ID", "123")])).unwrap_err().to_string();
        assert!(e.contains("all five GitHub App variables"));
        let full = with(&[
            ("GITHUB_APP_ID", "123"),
            ("GITHUB_APP_SLUG", "skillescrow"),
            ("GITHUB_APP_PRIVATE_KEY", &format!("-----BEGIN RSA {0} KEY-----\nabc\n-----END RSA {0} KEY-----", "PRIVATE")),
            ("GITHUB_CLIENT_ID", "Iv1.abc"),
            ("GITHUB_CLIENT_SECRET", "secret"),
        ]);
        let c = Config::from_map(&full).unwrap();
        assert_eq!(c.github.as_ref().unwrap().slug, "skillescrow");
        // secrets stay out of Debug output
        assert!(!format!("{c:?}").contains("abc") && !format!("{c:?}").contains("secret"));
    }

    #[test]
    fn mainnet_makes_you_choose_an_rpc_provider() {
        let e = Config::from_map(&with(&[("STELLAR_NETWORK", "mainnet")])).unwrap_err().to_string();
        assert!(e.contains("STELLAR_RPC_URL: required"), "{e}");
        let c = Config::from_map(&with(&[("STELLAR_NETWORK", "mainnet"), ("STELLAR_RPC_URL", "https://rpc.example/")])).unwrap();
        assert_eq!(c.rpc_url, "https://rpc.example");
        assert_eq!(c.network_passphrase, "Public Global Stellar Network ; September 2015");
        assert!(c.explorer_tx_template.contains("/explorer/public/"));
    }

    #[test]
    fn relayer_secret_is_refused_on_mainnet() {
        let sk = format!("S{}", "A".repeat(55));
        assert!(Config::from_map(&with(&[("RELAYER_SECRET", &sk)])).is_ok());
        let e = Config::from_map(&with(&[("RELAYER_SECRET", &sk), ("STELLAR_NETWORK", "mainnet")])).unwrap_err().to_string();
        assert!(e.contains("must not be used on mainnet"));
    }

    #[test]
    fn rate_limit_store_defaults_to_memory_and_accepts_postgres() {
        assert!(!Config::from_map(&with(&[])).unwrap().shared_rate_limits);
        assert!(Config::from_map(&with(&[("RATE_LIMIT_STORE", "postgres")])).unwrap().shared_rate_limits);
        assert!(Config::from_map(&with(&[("RATE_LIMIT_STORE", "redis")])).unwrap_err().to_string().contains("RATE_LIMIT_STORE"));
    }

    #[test]
    fn vault_relayer_signer_needs_its_settings_and_no_local_key() {
        let vault = [("VAULT_ADDR", "https://vault.internal:8200"), ("VAULT_TRANSIT_KEY", "relayer"), ("VAULT_TOKEN", "s.testtoken")];
        let mut ok = vault.to_vec();
        ok.push(("RELAYER_SIGNER", "vault"));
        assert_eq!(Config::from_map(&with(&ok)).unwrap().relayer_signer, "vault");
        let e = Config::from_map(&with(&[("RELAYER_SIGNER", "vault")])).unwrap_err().to_string();
        assert!(e.contains("VAULT_ADDR"));
        assert!(Config::from_map(&with(&[("RELAYER_SIGNER", "hsm")])).unwrap_err().to_string().contains("RELAYER_SIGNER"));
    }

    #[test]
    fn vault_accepts_a_token_or_approle_credentials() {
        let base_vault = [("RELAYER_SIGNER", "vault"), ("VAULT_ADDR", "https://vault.internal:8200"), ("VAULT_TRANSIT_KEY", "relayer")];
        let with_token = [("VAULT_TOKEN", "s.testtoken")];
        assert!(Config::from_map(&with(&[base_vault.as_slice(), with_token.as_slice()].concat())).is_ok());
        let with_approle = [("VAULT_ROLE_ID", "role"), ("VAULT_SECRET_ID", "secret")];
        assert!(Config::from_map(&with(&[base_vault.as_slice(), with_approle.as_slice()].concat())).is_ok());
        let half = [("VAULT_ROLE_ID", "role")];
        let e = Config::from_map(&with(&[base_vault.as_slice(), half.as_slice()].concat())).unwrap_err().to_string();
        assert!(e.contains("VAULT_ROLE_ID") || e.contains("VAULT_TOKEN"));
        let only_role = [("VAULT_ROLE_ID", "role")];
        assert!(Config::from_map(&with(&[base_vault.as_slice(), only_role.as_slice()].concat())).is_err());
    }

    #[test]
    fn ai_size_limits_are_bounded_and_tunable() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!(c.ai_max_diff_chars, 240_000);
        assert_eq!(c.ai_max_pr_body_chars, 4_000);
        assert_eq!(c.ai_max_issue_chars, 8_000);
        assert_eq!(c.ai_max_context_chars, 24_000);
        let c = Config::from_map(&with(&[("AI_MAX_DIFF_CHARS", "20000"), ("AI_MAX_ISSUE_CHARS", "1500")])).unwrap();
        assert_eq!(c.ai_max_diff_chars, 20_000);
        assert_eq!(c.ai_max_issue_chars, 1_500);
        assert!(Config::from_map(&with(&[("AI_MAX_DIFF_CHARS", "10")])).is_err());
        assert!(Config::from_map(&with(&[("AI_MAX_DIFF_CHARS", "99999999")])).is_err());
        assert!(Config::from_map(&with(&[("AI_MAX_ISSUE_CHARS", "0")])).is_err());
    }

    #[test]
    fn tx_inclusion_fee_cap_is_bounded() {
        assert_eq!(Config::from_map(&base()).unwrap().tx_inclusion_fee_cap, 10_000);
        assert_eq!(Config::from_map(&with(&[("TX_INCLUSION_FEE_CAP", "500")])).unwrap().tx_inclusion_fee_cap, 500);
        assert!(Config::from_map(&with(&[("TX_INCLUSION_FEE_CAP", "10")])).is_err());
    }

    #[test]
    fn rejects_malformed_values() {
        assert!(Config::from_map(&with(&[("BOUNTY_CONTRACT_ID", "GABC")])).is_err());
        assert!(Config::from_map(&with(&[("SESSION_SECRET", "short")])).is_err());
        assert!(Config::from_map(&with(&[("PORT", "abc")])).is_err());
        assert!(Config::from_map(&with(&[("STELLAR_RPC_URL", "ftp://x")])).is_err());
        assert!(Config::from_map(&with(&[("STELLAR_NETWORK", "devnet")])).is_err());
        assert!(Config::from_map(&with(&[("ADMIN_GITHUB_IDS", "1,x")])).is_err());
        assert!(Config::from_map(&with(&[("TOKEN_MIN_AMOUNT", "10"), ("TOKEN_MAX_AMOUNT", "5")])).is_err());
        assert!(Config::from_map(&with(&[("AI_TIMEOUT_SECS", "0")])).is_err());
        assert!(Config::from_map(&with(&[("AI_TIMEOUT_SECS", "180")])).is_err());
        assert!(Config::from_map(&with(&[("AI_TIMEOUT_SECS", "240")])).is_err());
    }

    #[test]
    fn ai_timeout_defaults_to_120_and_accepts_values_below_lease() {
        assert_eq!(Config::from_map(&base()).unwrap().ai_timeout_secs, 120);
        assert_eq!(Config::from_map(&with(&[("AI_TIMEOUT_SECS", "45")])).unwrap().ai_timeout_secs, 45);
        assert_eq!(Config::from_map(&with(&[("AI_TIMEOUT_SECS", "179")])).unwrap().ai_timeout_secs, 179);
    }

    #[test]
    fn periodic_intervals_default_to_the_old_fixed_values() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!((c.reminder_interval_secs, c.alert_interval_secs, c.housekeeping_interval_secs), (3_600, 60, 21_600));
    }

    #[test]
    fn periodic_intervals_can_be_tuned_within_their_bounds() {
        let c = Config::from_map(&with(&[
            ("REMINDER_INTERVAL_SECS", "300"),
            ("ALERT_INTERVAL_SECS", "10"),
            ("HOUSEKEEPING_INTERVAL_SECS", "600"),
        ]))
        .unwrap();
        assert_eq!((c.reminder_interval_secs, c.alert_interval_secs, c.housekeeping_interval_secs), (300, 10, 600));
        // the smallest and largest allowed values are accepted
        assert!(
            Config::from_map(&with(&[
                ("REMINDER_INTERVAL_SECS", "60"),
                ("ALERT_INTERVAL_SECS", "5"),
                ("HOUSEKEEPING_INTERVAL_SECS", "604800")
            ]))
            .is_ok()
        );
    }

    #[test]
    fn periodic_intervals_refuse_zero_and_out_of_range_values() {
        for key in ["REMINDER_INTERVAL_SECS", "ALERT_INTERVAL_SECS", "HOUSEKEEPING_INTERVAL_SECS"] {
            let zero = Config::from_map(&with(&[(key, "0")])).unwrap_err().to_string();
            assert!(zero.contains(key) && zero.contains("must not be zero"), "{zero}");
            assert!(Config::from_map(&with(&[(key, "1")])).is_err(), "{key} below its minimum");
            assert!(Config::from_map(&with(&[(key, "99999999")])).is_err(), "{key} above its maximum");
            assert!(Config::from_map(&with(&[(key, "soon")])).is_err(), "{key} not a number");
        }
        // alerts may be checked every few seconds, reminders may not
        assert!(Config::from_map(&with(&[("ALERT_INTERVAL_SECS", "5")])).is_ok());
        assert!(Config::from_map(&with(&[("REMINDER_INTERVAL_SECS", "5")])).is_err());
    }

    #[test]
    fn helpers() {
        let c = Config::from_map(&with(&[
            ("TOKEN_XLM_CONTRACT_ID", "CXLMXLMX"),
            ("ADMIN_GITHUB_IDS", "7,9"),
            ("API_PUBLIC_URL", "https://api.example/"),
        ]))
        .unwrap();
        assert_eq!(c.symbol_for("CXLMXLMX"), "XLM");
        assert_eq!(c.symbol_for("CABCDEF"), "CABC…");
        assert!(c.is_admin(9) && !c.is_admin(8));
        assert!(c.secure_cookies());
        assert_eq!(c.api_public_url, "https://api.example");
        assert_eq!(c.explorer_tx("abc"), "https://stellar.expert/explorer/testnet/tx/abc");
    }

    #[test]
    fn ai_pricing_and_budget_defaults() {
        let c = Config::from_map(&base()).unwrap();
        assert_eq!(c.ai_price_input_per_mtok, 3.0);
        assert_eq!(c.ai_price_output_per_mtok, 15.0);
        assert_eq!(c.ai_daily_budget_usd, None);
        assert_eq!(c.ai_monthly_budget_usd, None);
    }

    #[test]
    fn ai_pricing_and_budget_custom() {
        let c = Config::from_map(&with(&[
            ("AI_PRICE_INPUT_PER_MTOK", "2.5"),
            ("AI_PRICE_OUTPUT_PER_MTOK", "12.5"),
            ("AI_DAILY_BUDGET_USD", "50"),
            ("AI_MONTHLY_BUDGET_USD", "1000"),
        ]))
        .unwrap();
        assert_eq!(c.ai_price_input_per_mtok, 2.5);
        assert_eq!(c.ai_price_output_per_mtok, 12.5);
        assert_eq!(c.ai_daily_budget_usd, Some(50.0));
        assert_eq!(c.ai_monthly_budget_usd, Some(1000.0));
    }

    #[test]
    fn ai_pricing_must_be_positive() {
        let e = Config::from_map(&with(&[("AI_PRICE_INPUT_PER_MTOK", "0")])).unwrap_err().to_string();
        assert!(e.contains("must be positive"));
    }

    // ---- .env.example and the loader must agree (the file new contributors copy first) ----

    /// Keys the process reads outside `Config` (in `escrowd`'s start-up code), so `.env.example` may list them.
    const READ_OUTSIDE_CONFIG: &[&str] = &["LOG_FORMAT", "AUTO_MIGRATE"];

    /// Every key `Config::from_map` reads, split by whether it must be set. Read from this file's own source, so a new
    /// key is picked up without editing the test.
    fn keys_read_by_the_loader() -> (std::collections::BTreeSet<String>, std::collections::BTreeSet<String>) {
        let source = include_str!("config.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let any = Regex::new(r#"\(\s*(?:&mut r,\s*)?"([A-Z][A-Z0-9_]{2,})""#).unwrap();
        let must_be_set = Regex::new(r#"\.(?:required|secret_min)\("([A-Z][A-Z0-9_]{2,})""#).unwrap();
        let all = any.captures_iter(production).map(|c| c[1].to_string()).collect();
        let required = must_be_set.captures_iter(production).map(|c| c[1].to_string()).collect();
        (all, required)
    }

    /// Keys in `.env.example`: `(listed at all, listed uncommented)`. A line `# KEY=value` marks an optional key.
    fn keys_in_env_example() -> (std::collections::BTreeSet<String>, std::collections::BTreeSet<String>) {
        let line = Regex::new(r"^(#\s*)?([A-Z][A-Z0-9_]{2,})=").unwrap();
        let (mut listed, mut active) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
        for l in include_str!("../../../.env.example").lines() {
            if let Some(c) = line.captures(l.trim_start()) {
                listed.insert(c[2].to_string());
                if c.get(1).is_none() {
                    active.insert(c[2].to_string());
                }
            }
        }
        (listed, active)
    }

    #[test]
    fn env_example_and_config_loader_agree() {
        let (read, required) = keys_read_by_the_loader();
        let (listed, active) = keys_in_env_example();
        assert!(read.len() > 30 && listed.len() > 30, "the key scan found too little: {} read, {} listed", read.len(), listed.len());
        let missing_from_example: Vec<_> = read.difference(&listed).collect();
        let unknown_to_config: Vec<_> =
            listed.iter().filter(|k| !read.contains(*k) && !READ_OUTSIDE_CONFIG.contains(&k.as_str())).collect();
        let required_but_commented: Vec<_> = required.iter().filter(|k| !active.contains(*k)).collect();
        assert!(
            missing_from_example.is_empty() && unknown_to_config.is_empty() && required_but_commented.is_empty(),
            ".env.example and Config disagree:\n  read by Config but missing from .env.example: {missing_from_example:?}\n  \
             in .env.example but not read by Config: {unknown_to_config:?}\n  \
             required by Config but commented out (a # line means optional): {required_but_commented:?}"
        );
    }
}
