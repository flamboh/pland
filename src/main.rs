use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use clap::{Args, Parser, Subcommand};
use rand::{Rng, distr::Alphanumeric};
use reqwest::blocking::{Client, multipart};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const API: &str = "https://api.cloudflare.com/client/v4";
const MAX_FILES: usize = 1_000;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const COMPATIBILITY_DATE: &str = "2025-05-19";
const VERIFY_DELAYS_SECONDS: &[u64] = &[0, 1, 2, 4, 8, 10, 10, 10];
const GETTING_STARTED: &str = include_str!("../README.md");

#[derive(Parser)]
#[command(
    version,
    about = "Publish temporary HTML plans with Cloudflare Drop",
    after_help = "Examples:\n  pland plan.html\n  pland ./site --json\n  pland check plan.html\n  pland info"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    publish: PublishArgs,
}

#[derive(Subcommand)]
enum Command {
    Publish(PublishArgs),
    Check(PathArgs),
    Info(OutputArgs),
}

#[derive(Args, Clone, Default)]
struct PublishArgs {
    path: Option<PathBuf>,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    no_verify: bool,
}

#[derive(Args)]
struct PathArgs {
    path: PathBuf,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct OutputArgs {
    #[arg(long)]
    json: bool,
}

#[derive(Debug)]
struct PlandError {
    code: &'static str,
    message: String,
    retryable: bool,
}

impl PlandError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }
    fn retryable(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: true,
        }
    }
}

type Result<T> = std::result::Result<T, PlandError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    version: u8,
    status: String,
    url: String,
    claim_url: String,
    created_at: String,
    expires_at: String,
    source: String,
}

#[derive(Deserialize)]
struct Envelope<T> {
    result: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Challenge {
    challenge_token: String,
    seed: String,
    k: usize,
    g: usize,
}

#[derive(Deserialize)]
struct Provisioned {
    account: Account,
    claim: Claim,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Account {
    id: String,
    name: String,
    api_token: String,
    expires_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Claim {
    token: String,
    url: String,
    expires_at: String,
}

#[derive(Deserialize)]
struct UploadSession {
    jwt: String,
    buckets: Vec<Vec<String>>,
}

#[derive(Deserialize)]
struct UploadResult {
    jwt: Option<String>,
}

#[derive(Deserialize)]
struct Subdomain {
    subdomain: String,
}

#[derive(Clone, Serialize)]
struct ManifestEntry {
    hash: String,
    size: u64,
}

struct Asset {
    hash: String,
    encoded: String,
    content_type: &'static str,
}

#[derive(Debug)]
struct Site {
    _temp: TempDir,
    root: PathBuf,
    source: PathBuf,
}

fn err(code: &'static str, context: &str, error: impl std::fmt::Display) -> PlandError {
    PlandError::new(code, format!("{context}: {error}"))
}

fn main() {
    let cli = Cli::parse();
    let json_output = match &cli.command {
        Some(Command::Publish(args)) => args.json,
        Some(Command::Check(args)) => args.json,
        Some(Command::Info(args)) => args.json,
        None => cli.publish.json,
    };
    if let Err(error) = run(cli) {
        if json_output {
            println!("{}", serde_json::to_string_pretty(&json!({
                "version": 1, "status": "error",
                "error": { "code": error.code, "message": error.message, "retryable": error.retryable }
            })).unwrap());
        } else {
            eprintln!("pland: {}", error.message);
        }
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Some(Command::Check(args)) => {
            let site = prepare_site(&args.path)?;
            let source = site.source.display().to_string();
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"version":1,"status":"valid","source":source})
                    )
                    .unwrap()
                );
            } else {
                println!("Valid: {source}");
            }
        }
        Some(Command::Info(args)) => {
            let receipt = load_receipt()?;
            if args.json {
                println!("{}", serde_json::to_string_pretty(&receipt).unwrap());
            } else {
                println!("{}\nExpires: {}", receipt.url, receipt.expires_at);
            }
        }
        Some(Command::Publish(args)) => publish_command(args)?,
        None if cli.publish.path.is_none() => print!("{GETTING_STARTED}"),
        None => publish_command(cli.publish)?,
    }
    Ok(())
}

fn publish_command(args: PublishArgs) -> Result<()> {
    let path = args
        .path
        .ok_or_else(|| PlandError::new("INVALID_ARGUMENTS", "pland publish requires a path."))?;
    if !args.json {
        eprintln!("Publishing temporary plan with Cloudflare Drop…");
    }
    let receipt = publish(&path, args.name.as_deref(), !args.no_verify)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&receipt).unwrap());
    } else {
        println!("{}", receipt.url);
    }
    Ok(())
}

fn prepare_site(input: &Path) -> Result<Site> {
    let source =
        fs::canonicalize(input).map_err(|e| err("INVALID_SOURCE", "Source does not exist", e))?;
    let metadata =
        fs::metadata(&source).map_err(|e| err("INVALID_SOURCE", "Cannot inspect source", e))?;
    let temp = tempfile::tempdir()
        .map_err(|e| err("INVALID_SOURCE", "Cannot create staging directory", e))?;
    let root = temp.path().to_path_buf();
    if metadata.is_file() {
        if source
            .extension()
            .and_then(|v| v.to_str())
            .map(|v| v.eq_ignore_ascii_case("html"))
            != Some(true)
        {
            return Err(PlandError::new(
                "INVALID_SOURCE",
                "Expected an HTML file or a directory containing index.html.",
            ));
        }
        if metadata.len() > MAX_FILE_BYTES {
            return Err(PlandError::new(
                "ASSET_TOO_LARGE",
                "HTML file exceeds Cloudflare's 5 MiB limit.",
            ));
        }
        fs::copy(&source, root.join("index.html"))
            .map_err(|e| err("INVALID_SOURCE", "Cannot stage HTML", e))?;
    } else if metadata.is_dir() {
        if !source.join("index.html").is_file() {
            return Err(PlandError::new(
                "MISSING_INDEX",
                "Directory does not contain index.html.",
            ));
        }
        copy_tree(&source, &root, &mut 0)?;
    } else {
        return Err(PlandError::new(
            "INVALID_SOURCE",
            "Expected an HTML file or directory.",
        ));
    }
    Ok(Site {
        _temp: temp,
        root,
        source,
    })
}

fn copy_tree(from: &Path, to: &Path, count: &mut usize) -> Result<()> {
    fs::create_dir_all(to).map_err(|e| err("INVALID_SOURCE", "Cannot stage directory", e))?;
    for entry in
        fs::read_dir(from).map_err(|e| err("INVALID_SOURCE", "Cannot read directory", e))?
    {
        let entry = entry.map_err(|e| err("INVALID_SOURCE", "Cannot read directory entry", e))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if matches!(
            name_text.as_ref(),
            ".env" | ".git" | ".wrangler" | "id_rsa" | "id_ed25519"
        ) || name_text.starts_with(".env.")
        {
            return Err(PlandError::new(
                "SENSITIVE_ASSET",
                format!(
                    "Refusing to publish sensitive path: {}",
                    entry.path().display()
                ),
            ));
        }
        let kind = entry
            .file_type()
            .map_err(|e| err("INVALID_SOURCE", "Cannot inspect path", e))?;
        if kind.is_symlink() {
            return Err(PlandError::new(
                "SENSITIVE_ASSET",
                format!(
                    "Refusing to follow symbolic link: {}",
                    entry.path().display()
                ),
            ));
        }
        let destination = to.join(&name);
        if kind.is_dir() {
            copy_tree(&entry.path(), &destination, count)?;
        } else if kind.is_file() {
            *count += 1;
            if *count > MAX_FILES {
                return Err(PlandError::new(
                    "TOO_MANY_ASSETS",
                    "Site exceeds Cloudflare's 1,000-file limit.",
                ));
            }
            let length = entry
                .metadata()
                .map_err(|e| err("INVALID_SOURCE", "Cannot inspect asset", e))?
                .len();
            if length > MAX_FILE_BYTES {
                return Err(PlandError::new(
                    "ASSET_TOO_LARGE",
                    format!(
                        "{} exceeds Cloudflare's 5 MiB limit.",
                        entry.path().display()
                    ),
                ));
            }
            fs::copy(entry.path(), destination)
                .map_err(|e| err("INVALID_SOURCE", "Cannot stage asset", e))?;
        }
    }
    Ok(())
}

fn collect_assets(
    root: &Path,
) -> Result<(BTreeMap<String, ManifestEntry>, HashMap<String, Asset>)> {
    let mut manifest = BTreeMap::new();
    let mut assets = HashMap::new();
    collect_assets_at(root, root, &mut manifest, &mut assets)?;
    Ok((manifest, assets))
}

fn collect_assets_at(
    root: &Path,
    dir: &Path,
    manifest: &mut BTreeMap<String, ManifestEntry>,
    assets: &mut HashMap<String, Asset>,
) -> Result<()> {
    for entry in
        fs::read_dir(dir).map_err(|e| err("INVALID_SOURCE", "Cannot read staged assets", e))?
    {
        let entry = entry.map_err(|e| err("INVALID_SOURCE", "Cannot read asset", e))?;
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|e| err("INVALID_SOURCE", "Cannot inspect asset", e))?
            .is_dir()
        {
            collect_assets_at(root, &path, manifest, assets)?;
            continue;
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .map_err(|e| err("INVALID_SOURCE", "Cannot read asset", e))?;
        let encoded = BASE64.encode(&bytes);
        let extension = path
            .extension()
            .and_then(|v| v.to_str())
            .map(|v| format!(".{v}"))
            .unwrap_or_default();
        let digest = Sha256::digest(format!("{encoded}{extension}").as_bytes());
        let hash = digest[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        manifest.insert(
            format!("/{relative}"),
            ManifestEntry {
                hash: hash.clone(),
                size: bytes.len() as u64,
            },
        );
        assets.entry(hash.clone()).or_insert(Asset {
            hash,
            encoded,
            content_type: content_type(&path),
        });
    }
    Ok(())
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("pland/0.2.0")
        .build()
        .map_err(|e| err("DEPLOY_FAILED", "Cannot create HTTP client", e))
}

fn parse_response<T: DeserializeOwned>(
    response: reqwest::blocking::Response,
    context: &str,
) -> Result<T> {
    let status = response.status();
    let text = response.text().unwrap_or_default();
    if !status.is_success() {
        return Err(PlandError::retryable(
            "DEPLOY_FAILED",
            format!("{context} failed ({status}): {}", redact(&text)),
        ));
    }
    serde_json::from_str::<Envelope<T>>(&text)
        .map(|value| value.result)
        .map_err(|e| err("DEPLOY_FAILED", &format!("Invalid {context} response"), e))
}

fn redact(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            if word.contains("claim-preview?") {
                "[REDACTED]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn bearer(token: &str) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|e| err("DEPLOY_FAILED", "Invalid API token", e))?;
    headers.insert(AUTHORIZATION, value);
    Ok(headers)
}

fn solve_challenge(challenge: &Challenge) -> Result<String> {
    if challenge.k == 0 || challenge.g == 0 || challenge.k.saturating_mul(challenge.g) > 64_000_000
    {
        return Err(PlandError::new(
            "DEPLOY_FAILED",
            "Cloudflare returned an unsupported proof-of-work challenge.",
        ));
    }
    let seed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&challenge.seed)
        .map_err(|e| err("DEPLOY_FAILED", "Invalid proof-of-work seed", e))?;
    if seed.len() != 32 {
        return Err(PlandError::new(
            "DEPLOY_FAILED",
            "Cloudflare returned an invalid proof-of-work seed.",
        ));
    }
    let mut hash = Sha256::digest(seed).to_vec();
    let mut checkpoints = Vec::with_capacity((challenge.k + 1) * 32);
    checkpoints.extend_from_slice(&hash);
    for _ in 0..challenge.k {
        for _ in 0..challenge.g {
            hash = Sha256::digest(&hash).to_vec();
        }
        checkpoints.extend_from_slice(&hash);
    }
    Ok(BASE64.encode(checkpoints))
}

fn publish(path: &Path, requested_name: Option<&str>, verify: bool) -> Result<Receipt> {
    let site = prepare_site(path)?;
    let (manifest, assets) = collect_assets(&site.root)?;
    let client = client()?;

    let challenge: Challenge = parse_response(
        client
            .post(format!("{API}/provisioning/previews/challenge"))
            .json(&json!({}))
            .send()
            .map_err(|e| err("DEPLOY_FAILED", "Challenge request failed", e))?,
        "challenge",
    )?;
    let checkpoints = solve_challenge(&challenge)?;
    let provision_body = json!({
        "client":"web", "source":"drop", "termsOfService":"https://www.cloudflare.com/terms/",
        "privacyPolicy":"https://www.cloudflare.com/privacypolicy/", "acceptTermsOfService":"yes",
        "challengeToken":challenge.challenge_token, "solution":{"checkpoints":checkpoints}
    });
    let provisioned: Provisioned = parse_response(
        client
            .post(format!("{API}/provisioning/previews"))
            .json(&provision_body)
            .send()
            .map_err(|e| err("DEPLOY_FAILED", "Provisioning failed", e))?,
        "provisioning",
    )?;

    let random: String = rand::rng()
        .sample_iter(&Alphanumeric)
        .take(12)
        .map(char::from)
        .collect::<String>()
        .to_ascii_lowercase();
    let script_name = requested_name
        .map(sanitize_name)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("drop-{random}"));
    let session: UploadSession = parse_response(
        client
            .post(format!(
                "{API}/accounts/{}/workers/scripts/{script_name}/assets-upload-session",
                provisioned.account.id
            ))
            .headers(bearer(&provisioned.account.api_token)?)
            .json(&json!({"manifest":manifest}))
            .send()
            .map_err(|e| err("DEPLOY_FAILED", "Asset session failed", e))?,
        "asset session",
    )?;

    let mut upload_jwt = session.jwt;
    for bucket in session.buckets {
        let mut form = multipart::Form::new();
        for hash in bucket {
            let asset = assets.get(&hash).ok_or_else(|| {
                PlandError::new(
                    "DEPLOY_FAILED",
                    "Cloudflare requested an unknown asset hash.",
                )
            })?;
            let part = multipart::Part::text(asset.encoded.clone())
                .file_name(asset.hash.clone())
                .mime_str(asset.content_type)
                .map_err(|e| err("DEPLOY_FAILED", "Cannot encode multipart asset", e))?;
            form = form.part(hash, part);
        }
        let result: UploadResult = parse_response(
            client
                .post(format!(
                    "{API}/accounts/{}/workers/assets/upload?base64=true",
                    provisioned.account.id
                ))
                .headers(bearer(&upload_jwt)?)
                .multipart(form)
                .send()
                .map_err(|e| err("DEPLOY_FAILED", "Asset upload failed", e))?,
            "asset upload",
        )?;
        if let Some(jwt) = result.jwt {
            upload_jwt = jwt;
        }
    }

    let metadata = json!({"compatibility_date":COMPATIBILITY_DATE,"assets":{"jwt":upload_jwt,"config":{"not_found_handling":"single-page-application"}},"bindings":[{"name":"ASSETS","type":"assets"}]});
    let mut preview_form = multipart::Form::new()
        .text("metadata", metadata.to_string())
        .text("manifest", serde_json::to_string(&manifest).unwrap());
    for asset in assets.values() {
        preview_form = preview_form.part(
            asset.hash.clone(),
            multipart::Part::text(asset.encoded.clone())
                .file_name(asset.hash.clone())
                .mime_str(asset.content_type)
                .map_err(|e| err("DEPLOY_FAILED", "Cannot encode preview asset", e))?,
        );
    }
    let preview_response = client
        .post(format!(
            "{API}/provisioning/previews/accounts/{}/scripts/{script_name}/assets?base64=true",
            provisioned.account.id
        ))
        .header("X-Claim-Token", &provisioned.claim.token)
        .multipart(preview_form)
        .send()
        .map_err(|e| err("DEPLOY_FAILED", "Preview asset upload failed", e))?;
    if !preview_response.status().is_success() {
        return Err(PlandError::retryable(
            "DEPLOY_FAILED",
            format!(
                "Preview asset upload failed ({}).",
                preview_response.status()
            ),
        ));
    }

    let deploy_form = multipart::Form::new().text("metadata", metadata.to_string());
    let deploy_response = client
        .put(format!(
            "{API}/accounts/{}/workers/scripts/{script_name}",
            provisioned.account.id
        ))
        .headers(bearer(&provisioned.account.api_token)?)
        .multipart(deploy_form)
        .send()
        .map_err(|e| err("DEPLOY_FAILED", "Worker deployment failed", e))?;
    if !deploy_response.status().is_success() {
        return Err(PlandError::retryable(
            "DEPLOY_FAILED",
            format!(
                "Worker deployment failed ({}): {}",
                deploy_response.status(),
                redact(&deploy_response.text().unwrap_or_default())
            ),
        ));
    }
    let _: Value = parse_response(
        client
            .post(format!(
                "{API}/accounts/{}/workers/scripts/{script_name}/subdomain",
                provisioned.account.id
            ))
            .headers(bearer(&provisioned.account.api_token)?)
            .header(CONTENT_TYPE, "application/json")
            .json(&json!({"enabled":true}))
            .send()
            .map_err(|e| err("DEPLOY_FAILED", "Subdomain enablement failed", e))?,
        "subdomain enablement",
    )?;
    let subdomain: Subdomain = parse_response(
        client
            .get(format!(
                "{API}/accounts/{}/workers/subdomain",
                provisioned.account.id
            ))
            .headers(bearer(&provisioned.account.api_token)?)
            .send()
            .map_err(|e| err("DEPLOY_FAILED", "Subdomain lookup failed", e))?,
        "subdomain lookup",
    )?;
    let url = format!("https://{script_name}.{}.workers.dev", subdomain.subdomain);
    let created_at = OffsetDateTime::now_utc().format(&Rfc3339).unwrap();
    let receipt = Receipt {
        version: 1,
        status: "live".into(),
        url,
        claim_url: provisioned.claim.url,
        created_at,
        expires_at: provisioned.claim.expires_at,
        source: site.source.display().to_string(),
    };
    save_receipt(&receipt)?;
    if verify {
        verify_url(&client, &receipt.url)?;
    }
    eprintln!(
        "Temporary account: {} (expires {})",
        provisioned.account.name, provisioned.account.expires_at
    );
    Ok(receipt)
}

fn sanitize_name(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(63)
        .collect()
}

fn verify_url(client: &Client, url: &str) -> Result<()> {
    let mut announced_wait = false;
    poll_verification(
        || match client.get(url).send() {
            Ok(response) if response.status().is_success() => Ok(()),
            Ok(response) => Err(format!("HTTP {}", response.status())),
            Err(error) => Err(error.to_string()),
        },
        |delay| {
            if !announced_wait {
                eprintln!("Waiting for the site to become available…");
                announced_wait = true;
            }
            thread::sleep(delay);
        },
    )
    .map_err(|last| {
        PlandError::retryable(
            "VERIFICATION_FAILED",
            format!(
                "Deployment completed and its receipt was saved, but {url} could not be verified: {last}"
            ),
        )
    })
}

fn poll_verification<F, S>(mut request: F, mut sleep: S) -> std::result::Result<(), String>
where
    F: FnMut() -> std::result::Result<(), String>,
    S: FnMut(Duration),
{
    let mut last = "verification did not run".to_string();
    for &seconds in VERIFY_DELAYS_SECONDS {
        if seconds > 0 {
            sleep(Duration::from_secs(seconds));
        }
        match request() {
            Ok(()) => return Ok(()),
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn pland_home() -> Result<PathBuf> {
    if let Some(home) = env::var_os("PLAND_HOME") {
        return Ok(PathBuf::from(home));
    }
    env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".pland"))
        .ok_or_else(|| PlandError::new("NO_DEPLOYMENT", "HOME is not set."))
}

fn save_receipt(receipt: &Receipt) -> Result<()> {
    let home = pland_home()?;
    fs::create_dir_all(&home).map_err(|e| err("DEPLOY_FAILED", "Cannot create pland home", e))?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))
        .map_err(|e| err("DEPLOY_FAILED", "Cannot protect pland home", e))?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(home.join("last.json"))
        .map_err(|e| err("DEPLOY_FAILED", "Cannot save receipt", e))?;
    file.write_all(format!("{}\n", serde_json::to_string_pretty(receipt).unwrap()).as_bytes())
        .map_err(|e| err("DEPLOY_FAILED", "Cannot save receipt", e))?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| err("DEPLOY_FAILED", "Cannot protect receipt", e))
}

fn load_receipt() -> Result<Receipt> {
    let text = fs::read_to_string(pland_home()?.join("last.json"))
        .map_err(|_| PlandError::new("NO_DEPLOYMENT", "No previous pland deployment was found."))?;
    serde_json::from_str(&text).map_err(|e| err("NO_DEPLOYMENT", "Stored receipt is invalid", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_worker_names() {
        assert_eq!(sanitize_name("Rust Port! 2026"), "rust-port--2026");
    }

    #[test]
    fn redacts_claim_urls() {
        assert_eq!(
            redact("failed https://dash.cloudflare.com/claim-preview?claimToken=secret now"),
            "failed [REDACTED] now"
        );
    }

    #[test]
    fn rejects_non_html_file() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("plan.md"), "# Plan").unwrap();
        assert_eq!(
            prepare_site(&temp.path().join("plan.md")).unwrap_err().code,
            "INVALID_SOURCE"
        );
    }

    #[test]
    fn bare_command_teaches_the_next_step() {
        assert!(GETTING_STARTED.contains("pland path/to/plan.html"));
        assert!(GETTING_STARTED.contains("--json"));
        assert!(GETTING_STARTED.contains("No Cloudflare account"));
    }

    #[test]
    fn verification_retries_until_the_site_is_live() {
        let mut attempts = 0;
        let mut delays = Vec::new();
        let result = poll_verification(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err("HTTP 404 Not Found".to_string())
                } else {
                    Ok(())
                }
            },
            |delay| delays.push(delay),
        );
        assert!(result.is_ok());
        assert_eq!(attempts, 3);
        assert_eq!(delays, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    }
}
