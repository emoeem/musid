//! LX Music (洛雪音乐) custom JS audio-source runtime and script manager for Musid.
//!
//! Runs user-imported LX Music v2/v3 custom source scripts (`globalThis.lx`) inside a hardened
//! `node --permission` child process with filesystem read access restricted to the generated
//! runtime wrapper and the script directory, zero ambient environment leakage, and bounded
//! request timeouts.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use md5_digest::{Digest, Md5};
use musid_dli::{
    AudioFormat, LyricDocument, LyricFormat, LyricLine, StreamInfo, StreamQuality, Track,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{SourceError, SourceResult};

const MANIFEST_VERSION: u32 = 1;
const MAX_SCRIPT_BYTES: usize = 10 * 1024 * 1024;
const STDERR_TAIL_BYTES: usize = 8 * 1024;
const INIT_TIMEOUT: Duration = Duration::from_secs(16);
const CALL_TIMEOUT: Duration = Duration::from_secs(16);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);

/// Compatibility runtime for the LX Music user API (`globalThis.lx`), adapted from VoiceFox's
/// battle-tested `wrapper.js` with CommonJS `module.exports` fallback support.
const LX_WRAPPER_JS: &str = r#"// Musid compatibility runtime for the LX Music custom source API (v2 / v3).
const fs = require('fs');
const http = require('http');
const https = require('https');
const crypto = require('crypto');
const zlib = require('zlib');
const vm = require('vm');
const { Console } = require('console');
const { URL, URLSearchParams } = require('url');

const protocolWrite = (value) => {
    try {
        fs.writeSync(1, JSON.stringify(value) + '\n');
    } catch (_) {}
};

globalThis.console = new Console({
    stdout: process.stderr,
    stderr: process.stderr,
});
globalThis.window = globalThis;
globalThis.self = globalThis;

const sourcePath = process.argv[2];
if (!sourcePath) {
    protocolWrite({ type: 'initError', error: 'no source script path provided' });
    process.exit(1);
}

let sourceCode = '';
try {
    sourceCode = fs.readFileSync(sourcePath, 'utf8');
} catch (error) {
    protocolWrite({ type: 'initError', error: `read source failed: ${error.message}` });
    process.exit(1);
}

function metadataValue(name) {
    const match = sourceCode.match(new RegExp(`@${name}\\s+([^\\r\\n*]+)`));
    return match ? match[1].trim() : '';
}

const currentScriptInfo = {
    name: metadataValue('name') || 'lx-source',
    description: metadataValue('description'),
    version: metadataValue('version'),
    author: metadataValue('author'),
    homepage: metadataValue('homepage') || metadataValue('repository'),
    rawScript: sourceCode,
};

const EVENT_NAMES = {
    request: 'request',
    inited: 'inited',
    updateAlert: 'updateAlert',
};
let requestHandler = null;
let initialized = false;
let showedUpdateAlert = false;

function normalizeHeaders(headers) {
    const normalized = {};
    for (const [key, value] of Object.entries(headers || {})) {
        if (value != null) normalized[key] = String(value);
    }
    return normalized;
}

function encodeFormData(formData, headers) {
    const boundary = `----musid-lx-${crypto.randomBytes(12).toString('hex')}`;
    const parts = [];
    for (const [key, value] of Object.entries(formData || {})) {
        parts.push(Buffer.from(
            `--${boundary}\r\nContent-Disposition: form-data; name="${key}"\r\n\r\n`
        ));
        parts.push(Buffer.isBuffer(value) ? value : Buffer.from(String(value)));
        parts.push(Buffer.from('\r\n'));
    }
    parts.push(Buffer.from(`--${boundary}--\r\n`));
    headers['Content-Type'] = `multipart/form-data; boundary=${boundary}`;
    return Buffer.concat(parts);
}

function encodeRequestBody(options, headers) {
    if (options.body != null) {
        if (Buffer.isBuffer(options.body) || typeof options.body === 'string') {
            return options.body;
        }
        const contentType = Object.entries(headers)
            .find(([key]) => key.toLowerCase() === 'content-type')?.[1] || '';
        if (contentType.includes('application/x-www-form-urlencoded')) {
            return new URLSearchParams(options.body).toString();
        }
        if (!contentType) headers['Content-Type'] = 'application/json';
        return JSON.stringify(options.body);
    }
    if (options.form != null) {
        headers['Content-Type'] = 'application/x-www-form-urlencoded';
        return new URLSearchParams(options.form).toString();
    }
    if (options.formData != null) {
        return encodeFormData(options.formData, headers);
    }
    return null;
}

function decodeResponse(buffer, encoding, callback) {
    switch ((encoding || '').toLowerCase()) {
        case 'gzip':
            zlib.gunzip(buffer, callback);
            break;
        case 'deflate':
            zlib.inflate(buffer, callback);
            break;
        case 'br':
            zlib.brotliDecompress(buffer, callback);
            break;
        default:
            callback(null, buffer);
            break;
    }
}

function lxRequest(url, options = {}, callback) {
    if (typeof options === 'function') {
        callback = options;
        options = {};
    }
    let activeRequest = null;
    let cancelled = false;
    const maxRedirects = Number.isInteger(options.follow_max) ? options.follow_max : 5;

    const perform = (target, redirectsLeft) => {
        if (cancelled) return;

        let parsed;
        try {
            parsed = new URL(target);
        } catch (error) {
            callback(error, null, null);
            return;
        }

        const headers = normalizeHeaders(options.headers);
        const body = encodeRequestBody(options, headers);
        if (body != null && !Object.keys(headers).some((key) => key.toLowerCase() === 'content-length')) {
            headers['Content-Length'] = Buffer.byteLength(body);
        }

        const transport = parsed.protocol === 'https:' ? https : http;
        activeRequest = transport.request(parsed, {
            method: String(options.method || 'GET').toUpperCase(),
            headers,
        }, (response) => {
            const statusCode = response.statusCode || 0;
            const location = response.headers.location;
            if (location && statusCode >= 300 && statusCode < 400 && redirectsLeft > 0) {
                response.resume();
                perform(new URL(location, parsed).toString(), redirectsLeft - 1);
                return;
            }

            const chunks = [];
            response.on('data', (chunk) => chunks.push(Buffer.from(chunk)));
            response.on('end', () => {
                const raw = Buffer.concat(chunks);
                decodeResponse(raw, response.headers['content-encoding'], (error, decoded) => {
                    if (error) {
                        callback(error, null, null);
                        return;
                    }

                    const text = decoded.toString();
                    let parsedBody = text;
                    try {
                        parsedBody = JSON.parse(text);
                    } catch (_) {}

                    const result = {
                        statusCode,
                        statusMessage: response.statusMessage || '',
                        headers: response.headers,
                        bytes: decoded.length,
                        raw: decoded,
                        body: parsedBody,
                    };
                    callback(null, result, parsedBody);
                });
            });
        });

        const timeout = Math.min(
            Math.max(Number(options.timeout) || 15000, 1),
            60000,
        );
        activeRequest.setTimeout(timeout, () => {
            activeRequest.destroy(new Error('request timeout'));
        });
        activeRequest.on('error', (error) => {
            if (!cancelled) callback(error, null, null);
        });
        if (body != null) activeRequest.write(body);
        activeRequest.end();
    };

    perform(url, maxRedirects);
    return () => {
        cancelled = true;
        if (activeRequest && !activeRequest.destroyed) activeRequest.destroy();
        activeRequest = null;
    };
}

const initTimer = setTimeout(() => {
    if (!initialized) {
        protocolWrite({ type: 'initError', error: 'source initialization timed out' });
    }
}, 15000);

globalThis.lx = {
    EVENT_NAMES,
    request: lxRequest,
    send(eventName, data) {
        if (!Object.values(EVENT_NAMES).includes(eventName)) {
            return Promise.reject(new Error(`unsupported event: ${eventName}`));
        }
        if (eventName === EVENT_NAMES.inited) {
            if (initialized) return Promise.reject(new Error('script is inited'));
            initialized = true;
            clearTimeout(initTimer);
        } else if (eventName === EVENT_NAMES.updateAlert) {
            if (showedUpdateAlert) {
                return Promise.reject(new Error('update alert can only be sent once'));
            }
            showedUpdateAlert = true;
        }
        protocolWrite({ type: 'event', event: eventName, data });
        return Promise.resolve();
    },
    on(eventName, handler) {
        if (eventName !== EVENT_NAMES.request) {
            return Promise.reject(new Error(`unsupported event: ${eventName}`));
        }
        requestHandler = handler;
        return Promise.resolve();
    },
    utils: {
        crypto: {
            aesEncrypt(buffer, mode, key, iv) {
                const buf = Buffer.isBuffer(buffer) ? buffer : Buffer.from(String(buffer));
                const keyBuf = Buffer.isBuffer(key) ? key : Buffer.from(String(key));
                const ivBuf = iv ? (Buffer.isBuffer(iv) ? iv : Buffer.from(String(iv))) : Buffer.alloc(0);
                const normalizedMode = String(mode || '').toLowerCase().includes('-')
                    ? String(mode).toLowerCase()
                    : `aes-${keyBuf.length * 8}-${String(mode || 'cbc').toLowerCase()}`;
                const cipher = crypto.createCipheriv(normalizedMode, keyBuf, ivBuf);
                return Buffer.concat([cipher.update(buf), cipher.final()]);
            },
            rsaEncrypt(buffer, key) {
                const buf = Buffer.isBuffer(buffer) ? buffer : Buffer.from(String(buffer));
                const padded = buf.length < 128
                    ? Buffer.concat([Buffer.alloc(128 - buf.length), buf])
                    : buf;
                return crypto.publicEncrypt({
                    key,
                    padding: crypto.constants.RSA_NO_PADDING,
                }, padded);
            },
            randomBytes(size) {
                return crypto.randomBytes(size);
            },
            md5(value) {
                return crypto.createHash('md5').update(value).digest('hex');
            },
        },
        buffer: {
            from(...args) {
                return Buffer.from(...args);
            },
            bufToString(buffer, format) {
                return Buffer.from(buffer, 'binary').toString(format);
            },
        },
        zlib: {
            inflate(buffer) {
                return new Promise((resolve, reject) => {
                    zlib.inflate(buffer, (error, data) => {
                        if (error) reject(error);
                        else resolve(data);
                    });
                });
            },
            deflate(data) {
                return new Promise((resolve, reject) => {
                    zlib.deflate(data, (error, buffer) => {
                        if (error) reject(error);
                        else resolve(buffer);
                    });
                });
            },
        },
    },
    currentScriptInfo,
    version: '2.0.0',
    env: 'desktop',
};

function sendResult(id, result) {
    protocolWrite({ id, result });
}

function sendError(id, error) {
    protocolWrite({ id, error: error?.message || String(error) });
}

function handleCall(command) {
    if (!requestHandler) {
        sendError(command.id, 'no request handler registered');
        return;
    }

    const timeoutMs = 15000;
    let timer;
    const request = Promise.resolve().then(() => requestHandler({
        action: command.action,
        source: command.source,
        info: command.info || {},
    }));
    const timeout = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(`source request timed out (${timeoutMs / 1000}s)`)), timeoutMs);
    });

    Promise.race([request, timeout]).then(
        (value) => sendResult(command.id, value),
        (error) => sendError(command.id, error),
    ).finally(() => clearTimeout(timer));
}

let inputBuffer = '';
process.stdin.on('data', (data) => {
    inputBuffer += data.toString();
    const lines = inputBuffer.split('\n');
    inputBuffer = lines.pop();
    for (const line of lines) {
        if (!line.trim()) continue;
        try {
            const command = JSON.parse(line);
            if (command.type === 'call') {
                handleCall(command);
            } else if (command.type === 'ping') {
                protocolWrite({ type: 'pong', id: command.id });
            }
        } catch (error) {
            console.error(error);
        }
    }
});
process.stdin.on('end', () => process.exit(0));

process.on('uncaughtException', (error) => {
    if (!initialized) protocolWrite({ type: 'initError', error: error.message });
    else console.error(error);
});
process.on('unhandledRejection', (error) => {
    const message = error?.message || String(error);
    if (!initialized) protocolWrite({ type: 'initError', error: message });
    else console.error(error);
});

try {
    const moduleObj = { exports: {} };
    const sandbox = {
        lx: globalThis.lx,
        console: globalThis.console,
        module: moduleObj,
        exports: moduleObj.exports,
        Buffer,
        URL,
        URLSearchParams,
        TextEncoder,
        TextDecoder,
        Uint8Array,
        ArrayBuffer,
        Promise,
        setTimeout,
        clearTimeout,
        setInterval,
        clearInterval,
        setImmediate,
        clearImmediate,
        atob: globalThis.atob,
        btoa: globalThis.btoa,
    };
    sandbox.window = sandbox;
    sandbox.self = sandbox;
    sandbox.globalThis = sandbox;
    vm.createContext(sandbox, {
        codeGeneration: {
            strings: false,
            wasm: false,
        },
    });
    vm.runInContext(sourceCode, sandbox, {
        filename: sourcePath,
        displayErrors: true,
    });
    if (!initialized && !requestHandler && moduleObj.exports && typeof moduleObj.exports.musicUrl === 'function') {
        const exported = moduleObj.exports;
        requestHandler = async ({ action, info }) => {
            const songId = info?.musicInfo?.songmid || info?.musicInfo?.hash || info?.musicInfo?.copyrightId || info?.songId || '';
            if (action === 'musicUrl') {
                return await exported.musicUrl(songId, info?.type || '320k', info?.musicInfo);
            }
            if (action === 'lyric' && typeof exported.lyric === 'function') {
                return await exported.lyric(songId, info?.musicInfo);
            }
            throw new Error(`unsupported action: ${action}`);
        };
        const qualities = ['128k', '320k', 'flac', 'flac24bit'];
        const actions = typeof exported.lyric === 'function' ? ['musicUrl', 'lyric'] : ['musicUrl'];
        const sources = {};
        for (const key of ['wy', 'tx', 'kg', 'kw', 'mg']) {
            sources[key] = { name: key, type: 'music', actions, qualitys: qualities };
        }
        globalThis.lx.send(EVENT_NAMES.inited, { status: true, sources });
    }
} catch (error) {
    protocolWrite({ type: 'initError', error: `load source failed: ${error.message}` });
}

if (initialized) clearTimeout(initTimer);
"#;

/// User-facing descriptor of one configured LX Music custom source script.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidLxScriptInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub description: String,
    pub origin: String,
    pub enabled: bool,
    pub platforms: Vec<String>,
    pub qualities: Vec<String>,
    pub last_error: Option<String>,
}

/// Snapshot of Musid's LX Music custom source configuration and runtime status.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
pub struct MusidLxState {
    pub prefer_lx: bool,
    pub node_available: bool,
    pub voicefox_importable: u32,
    pub scripts: Vec<MusidLxScriptInfo>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredLxManifest {
    #[serde(default = "default_manifest_version")]
    version: u32,
    #[serde(default = "default_prefer_lx")]
    prefer_lx: bool,
    #[serde(default)]
    scripts: Vec<StoredLxScript>,
}

const fn default_manifest_version() -> u32 {
    MANIFEST_VERSION
}

const fn default_prefer_lx() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredLxScript {
    id: String,
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    description: String,
    origin: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    platforms: Vec<String>,
    #[serde(default)]
    qualities: Vec<String>,
    #[serde(default)]
    last_error: Option<String>,
}

const fn default_enabled() -> bool {
    true
}

impl StoredLxScript {
    fn to_info(&self) -> MusidLxScriptInfo {
        MusidLxScriptInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            version: self.version.clone(),
            author: self.author.clone(),
            description: self.description.clone(),
            origin: self.origin.clone(),
            enabled: self.enabled,
            platforms: self.platforms.clone(),
            qualities: self.qualities.clone(),
            last_error: self.last_error.clone(),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ScriptMetadata {
    name: String,
    version: String,
    author: String,
    description: String,
}

fn parse_script_metadata(code: &str, fallback_name: &str) -> ScriptMetadata {
    let mut meta = ScriptMetadata::default();
    for line in code.lines().take(120) {
        let trimmed = line.trim().trim_start_matches(['/', '*', '!']).trim();
        if let Some(rest) = trimmed.strip_prefix("@name")
            && meta.name.is_empty()
        {
            meta.name = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("@version")
            && meta.version.is_empty()
        {
            meta.version = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("@author")
            && meta.author.is_empty()
        {
            meta.author = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("@description")
            && meta.description.is_empty()
        {
            meta.description = rest.trim().to_owned();
        }
    }
    if meta.name.is_empty() {
        meta.name = fallback_name.to_owned();
    }
    meta
}

fn fallback_script_name(origin: &str) -> String {
    let trimmed = origin.trim().trim_end_matches('/');
    let tail = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("lx-source")
        .split('?')
        .next()
        .unwrap_or("lx-source")
        .trim_end_matches(".js");
    if tail.is_empty() || tail.eq_ignore_ascii_case("latest") {
        let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() >= 2 {
            let parent = parts[parts.len() - 2];
            if !parent.is_empty() && !parent.contains('.') {
                return parent.to_owned();
            }
        }
    }
    if tail.is_empty() {
        "lx-source".to_owned()
    } else {
        tail.to_owned()
    }
}

fn script_id_for_origin(origin: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(origin.trim().as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Maps a compiled-in musid provider ID to its LX Music platform code.
pub(crate) fn lx_platform_of(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "netease" => Some("wy"),
        "qqmusic" => Some("tx"),
        "kugou" => Some("kg"),
        "kuwo" => Some("kw"),
        "migu" => Some("mg"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug)]
struct NodeCapabilities {
    available: bool,
    supports_allow_net: bool,
}

fn node_capabilities() -> NodeCapabilities {
    static CAPS: OnceLock<NodeCapabilities> = OnceLock::new();
    *CAPS.get_or_init(|| {
        let permission_ok = Command::new("node")
            .args(["--permission", "-e", "process.exit(0)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !permission_ok {
            return NodeCapabilities {
                available: false,
                supports_allow_net: false,
            };
        }
        let supports_allow_net = Command::new("node")
            .args(["--permission", "--allow-net", "-e", "process.exit(0)"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        NodeCapabilities {
            available: true,
            supports_allow_net,
        }
    })
}

fn child_env_keys() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &[
            "PATH",
            "SYSTEMROOT",
            "SystemRoot",
            "WINDIR",
            "TEMP",
            "TMP",
            "USERPROFILE",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ]
    }
    #[cfg(not(windows))]
    {
        &[
            "PATH",
            "HOME",
            "TMPDIR",
            "LANG",
            "LC_ALL",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ]
    }
}

fn permission_path(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved.to_string_lossy().into_owned()
}

fn permission_dir_prefix(dir: &Path) -> String {
    let mut text = permission_path(dir);
    if !text.ends_with(std::path::MAIN_SEPARATOR) {
        text.push(std::path::MAIN_SEPARATOR);
    }
    text
}

/// Capabilities reported by a script's `EVENT_NAMES.inited` payload.
#[derive(Clone, Debug, Default)]
struct InitedCapabilities {
    /// Map of LX platform (`wy`, `tx`, `kg`, `kw`, `mg`) -> `(actions, qualities)`.
    sources: BTreeMap<String, (Vec<String>, Vec<String>)>,
}

impl InitedCapabilities {
    fn from_init_data(data: &Value) -> Result<Self, String> {
        let obj = data
            .get("sources")
            .and_then(Value::as_object)
            .ok_or_else(|| "script did not declare any sources in inited event".to_owned())?;
        if obj.is_empty() {
            return Err("script declared an empty sources table".to_owned());
        }
        let mut sources = BTreeMap::new();
        for (platform, entry) in obj {
            let actions: Vec<String> = entry
                .get("actions")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let qualities: Vec<String> = entry
                .get("qualitys")
                .or_else(|| entry.get("qualities"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if !actions.is_empty() {
                sources.insert(platform.clone(), (actions, qualities));
            }
        }
        if sources.is_empty() {
            return Err("script declared no playable actions".to_owned());
        }
        Ok(Self { sources })
    }

    fn platform_list(&self) -> Vec<String> {
        const ORDER: &[&str] = &["wy", "tx", "kg", "kw", "mg"];
        let mut list = Vec::new();
        for &known in ORDER {
            if self.sources.contains_key(known) {
                list.push(known.to_owned());
            }
        }
        for key in self.sources.keys() {
            if !ORDER.contains(&key.as_str()) {
                list.push(key.clone());
            }
        }
        list
    }

    fn quality_union(&self) -> Vec<String> {
        const ORDER: &[&str] = &["128k", "320k", "flac", "flac24bit", "hires"];
        let mut out = Vec::new();
        for &known in ORDER {
            if self
                .sources
                .values()
                .any(|(_, qs)| qs.iter().any(|q| q == known))
            {
                out.push(known.to_owned());
            }
        }
        out
    }

    fn supports_action(&self, platform: &str, action: &str) -> bool {
        self.sources
            .get(platform)
            .is_some_and(|(actions, _)| actions.iter().any(|a| a == action))
    }

    fn qualities_for(&self, platform: &str) -> &[String] {
        self.sources
            .get(platform)
            .map_or(&[], |(_, qualities)| qualities.as_slice())
    }
}

/// Supervised Node.js child process hosting one LX Music custom source script.
struct LxNodeEngine {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    output_rx: Mutex<std::sync::mpsc::Receiver<String>>,
    req_id: AtomicU64,
    capabilities: InitedCapabilities,
    pending_init: Mutex<Option<Result<InitedCapabilities, String>>>,
    stderr_tail: Arc<Mutex<String>>,
    orphan_responses: Mutex<HashMap<u64, Value>>,
}

impl LxNodeEngine {
    fn spawn(script_path: &Path, runtime_dir: &Path) -> Result<Self, String> {
        let caps = node_capabilities();
        if !caps.available {
            return Err(
                "Node.js (>= 20 with --permission) was not found; install Node.js to run LX custom sources"
                    .to_owned(),
            );
        }
        std::fs::create_dir_all(runtime_dir)
            .map_err(|e| format!("could not create LX runtime directory: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(runtime_dir, std::fs::Permissions::from_mode(0o700));
        }
        let wrapper_path = runtime_dir.join("lx_wrapper.js");
        let existing_matches =
            std::fs::read(&wrapper_path).is_ok_and(|bytes| bytes == LX_WRAPPER_JS.as_bytes());
        if !existing_matches {
            if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(runtime_dir)
                && tmp.write_all(LX_WRAPPER_JS.as_bytes()).is_ok()
            {
                let _ = tmp.persist(&wrapper_path);
            } else {
                std::fs::write(&wrapper_path, LX_WRAPPER_JS)
                    .map_err(|e| format!("could not write LX runtime wrapper: {e}"))?;
            }
        }

        let mut command = Command::new("node");
        command.env_clear();
        for key in child_env_keys() {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.arg("--permission");
        if caps.supports_allow_net {
            command.arg("--allow-net");
        }
        command
            .arg(format!(
                "--allow-fs-read={}",
                permission_path(&wrapper_path)
            ))
            .arg(format!("--allow-fs-read={}", permission_path(script_path)))
            .arg("--disable-proto=throw");
        if let Some(parent) = script_path.parent() {
            command.arg(format!("--allow-fs-read={}", permission_dir_prefix(parent)));
        }
        let mut child = command
            .arg(&wrapper_path)
            .arg(script_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn Node.js: {e}"))?;

        let stdin = child.stdin.take().ok_or("Node.js stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("Node.js stdout unavailable")?;
        let stderr = child.stderr.take().ok_or("Node.js stderr unavailable")?;

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        {
            let stderr_tail = Arc::clone(&stderr_tail);
            let _ = std::thread::Builder::new()
                .name("musid-lx-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    let mut tail: Vec<u8> = Vec::with_capacity(STDERR_TAIL_BYTES);
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                tail.extend_from_slice(line.as_bytes());
                                if tail.len() > STDERR_TAIL_BYTES {
                                    let overflow = tail.len() - STDERR_TAIL_BYTES;
                                    tail.drain(..overflow);
                                }
                                if let Ok(mut guard) = stderr_tail.lock() {
                                    *guard = String::from_utf8_lossy(&tail).trim().to_owned();
                                }
                            }
                        }
                    }
                });
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("musid-lx-stdout".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if tx.send(line.trim().to_owned()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });

        let mut engine = Self {
            child: Mutex::new(Some(child)),
            stdin: Mutex::new(Some(stdin)),
            output_rx: Mutex::new(rx),
            req_id: AtomicU64::new(1),
            capabilities: InitedCapabilities::default(),
            pending_init: Mutex::new(None),
            stderr_tail,
            orphan_responses: Mutex::new(HashMap::new()),
        };

        engine.ping()?;
        engine.capabilities = engine.wait_initialized()?;
        Ok(engine)
    }

    fn diagnostics(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default();
        if tail.is_empty() {
            String::new()
        } else {
            format!(" ({tail})")
        }
    }

    fn send_json(&self, payload: &Value) -> Result<(), String> {
        let mut line =
            serde_json::to_string(payload).map_err(|e| format!("serialize error: {e}"))?;
        line.push('\n');
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let stdin = guard
            .as_mut()
            .ok_or_else(|| "JS engine stdin closed".to_owned())?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("failed writing to JS engine: {e}{}", self.diagnostics()))
    }

    fn recv_line(&self, deadline: Instant, context: &str) -> Result<String, String> {
        let now = Instant::now();
        let remaining = deadline
            .checked_duration_since(now)
            .ok_or_else(|| format!("{context}: timed out{}", self.diagnostics()))?;
        let rx = self.output_rx.lock().unwrap_or_else(|e| e.into_inner());
        match rx.recv_timeout(remaining) {
            Ok(line) => Ok(line),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(format!("{context}: timed out{}", self.diagnostics()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{context}: JS engine exited{}", self.diagnostics()))
            }
        }
    }

    fn ping(&self) -> Result<(), String> {
        let id = self.req_id.fetch_add(1, Ordering::SeqCst);
        self.send_json(&json!({ "type": "ping", "id": id }))?;
        let _ = self.wait_response(id, Duration::from_secs(5))?;
        Ok(())
    }

    fn wait_initialized(&self) -> Result<InitedCapabilities, String> {
        if let Some(early) = self
            .pending_init
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return early;
        }
        let deadline = Instant::now() + INIT_TIMEOUT;
        loop {
            let line = self.recv_line(deadline, "LX source init")?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["type"].as_str() == Some("initError") {
                let err = msg["error"].as_str().unwrap_or("unknown init error");
                return Err(format!("{err}{}", self.diagnostics()));
            }
            if msg["type"].as_str() == Some("event") && msg["event"].as_str() == Some("inited") {
                return InitedCapabilities::from_init_data(&msg["data"]);
            }
        }
    }

    fn wait_response(&self, expected_id: u64, timeout: Duration) -> Result<Value, String> {
        if let Some(cached) = self
            .orphan_responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&expected_id)
        {
            return decode_call_response(cached);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let line = self.recv_line(deadline, "LX source request")?;
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["type"].as_str() == Some("initError") {
                let err = msg["error"].as_str().unwrap_or("unknown init error");
                *self.pending_init.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Err(format!("{err}{}", self.diagnostics())));
                continue;
            }
            if msg["type"].as_str() == Some("event") && msg["event"].as_str() == Some("inited") {
                *self.pending_init.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(InitedCapabilities::from_init_data(&msg["data"]));
                continue;
            }
            if msg["type"].as_str() == Some("pong") && msg["id"].as_u64() == Some(expected_id) {
                return Ok(Value::Null);
            }
            if let Some(id) = msg["id"].as_u64() {
                if id == expected_id {
                    return decode_call_response(msg);
                }
                self.orphan_responses
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id, msg);
            }
        }
    }

    fn call_action(&self, action: &str, source: &str, info: &Value) -> Result<Value, String> {
        let id = self.req_id.fetch_add(1, Ordering::SeqCst);
        self.send_json(&json!({
            "type": "call",
            "id": id,
            "action": action,
            "source": source,
            "info": info,
        }))?;
        self.wait_response(id, CALL_TIMEOUT)
    }

    fn shutdown(&self) {
        *self.stdin.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for LxNodeEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn decode_call_response(msg: Value) -> Result<Value, String> {
    if let Some(err) = msg.get("error").and_then(Value::as_str) {
        return Err(err.to_owned());
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

fn is_engine_transport_failure(message: &str) -> bool {
    [
        "JS engine",
        "timed out",
        "stdin",
        "no request handler",
        "exited",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Persistent manager for all imported LX Music custom source scripts and their live Node engines.
pub(crate) struct LxSourceManager {
    storage_dir: Option<PathBuf>,
    runtime_dir: PathBuf,
    manifest: Mutex<StoredLxManifest>,
    engines: Mutex<HashMap<String, Arc<Mutex<LxNodeEngine>>>>,
    http: reqwest::Client,
}

impl LxSourceManager {
    pub(crate) fn open(data_dir: Option<PathBuf>, cache_dir: Option<PathBuf>) -> Self {
        let storage_dir = data_dir.map(|d| d.join("musid").join("lx-sources"));
        let runtime_dir = cache_dir
            .unwrap_or_else(std::env::temp_dir)
            .join("musid")
            .join("lx-runtime");
        let manifest = storage_dir
            .as_ref()
            .and_then(|dir| std::fs::read(dir.join("manifest.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<StoredLxManifest>(&bytes).ok())
            .unwrap_or_else(|| StoredLxManifest {
                version: MANIFEST_VERSION,
                prefer_lx: true,
                scripts: Vec::new(),
            });
        let http = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .user_agent("lx-music-desktop/2.8.0")
            .build()
            .unwrap_or_default();
        Self {
            storage_dir,
            runtime_dir,
            manifest: Mutex::new(manifest),
            engines: Mutex::new(HashMap::new()),
            http,
        }
    }

    #[cfg(test)]
    fn in_dir(root: &Path) -> Self {
        Self::open(Some(root.join("data")), Some(root.join("cache")))
    }

    fn scripts_dir(&self) -> PathBuf {
        self.storage_dir
            .as_ref()
            .cloned()
            .unwrap_or_else(|| self.runtime_dir.join("ephemeral-scripts"))
            .join("scripts")
    }

    fn script_path(&self, id: &str) -> PathBuf {
        self.scripts_dir().join(format!("{id}.js"))
    }

    fn persist_manifest(&self, manifest: &StoredLxManifest) {
        let Some(ref dir) = self.storage_dir else {
            return;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        let Ok(bytes) = serde_json::to_vec_pretty(manifest) else {
            return;
        };
        let target = dir.join("manifest.json");
        if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(dir)
            && tmp.write_all(&bytes).is_ok()
        {
            let _ = tmp.persist(target);
        }
    }

    pub(crate) fn state(&self) -> MusidLxState {
        let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
        MusidLxState {
            prefer_lx: guard.prefer_lx,
            node_available: node_capabilities().available,
            voicefox_importable: discover_voicefox_scripts().len() as u32,
            scripts: guard.scripts.iter().map(StoredLxScript::to_info).collect(),
        }
    }

    pub(crate) fn prefer_lx(&self) -> bool {
        self.manifest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prefer_lx
    }

    pub(crate) fn has_enabled_scripts_for(&self, provider_id: &str) -> bool {
        let Some(platform) = lx_platform_of(provider_id) else {
            return false;
        };
        let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
        guard.scripts.iter().any(|s| {
            s.enabled && (s.platforms.is_empty() || s.platforms.iter().any(|p| p == platform))
        })
    }

    pub(crate) fn set_prefer_lx(&self, prefer_lx: bool) -> MusidLxState {
        {
            let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            guard.prefer_lx = prefer_lx;
            self.persist_manifest(&guard);
        }
        self.state()
    }

    pub(crate) fn set_enabled(&self, script_id: &str, enabled: bool) -> SourceResult<MusidLxState> {
        {
            let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .scripts
                .iter_mut()
                .find(|s| s.id == script_id)
                .ok_or_else(|| SourceError::InvalidConfig("LX source script not found".into()))?;
            entry.enabled = enabled;
            self.persist_manifest(&guard);
        }
        if !enabled {
            self.engines
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(script_id);
        }
        Ok(self.state())
    }

    pub(crate) fn move_script(&self, script_id: &str, delta: i32) -> SourceResult<MusidLxState> {
        {
            let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            let index = guard
                .scripts
                .iter()
                .position(|s| s.id == script_id)
                .ok_or_else(|| SourceError::InvalidConfig("LX source script not found".into()))?;
            let target = if delta < 0 {
                index.saturating_sub((-delta) as usize)
            } else {
                (index + delta as usize).min(guard.scripts.len().saturating_sub(1))
            };
            if index != target {
                let item = guard.scripts.remove(index);
                guard.scripts.insert(target, item);
                self.persist_manifest(&guard);
            }
        }
        Ok(self.state())
    }

    pub(crate) fn remove_script(&self, script_id: &str) -> SourceResult<MusidLxState> {
        {
            let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            let before = guard.scripts.len();
            guard.scripts.retain(|s| s.id != script_id);
            if guard.scripts.len() == before {
                return Err(SourceError::InvalidConfig(
                    "LX source script not found".into(),
                ));
            }
            self.persist_manifest(&guard);
        }
        self.engines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(script_id);
        let _ = std::fs::remove_file(self.script_path(script_id));
        Ok(self.state())
    }

    /// Imports or updates one script given its origin string (path or URL) and raw UTF-8 JS source.
    pub(crate) async fn install_script(
        self: &Arc<Self>,
        origin: String,
        code: String,
    ) -> SourceResult<MusidLxScriptInfo> {
        let trimmed_origin = origin.trim().to_owned();
        if trimmed_origin.is_empty() {
            return Err(SourceError::InvalidConfig(
                "Script origin cannot be empty".into(),
            ));
        }
        if code.trim().is_empty() {
            return Err(SourceError::InvalidConfig(
                "LX source script is empty".into(),
            ));
        }
        if code.len() > MAX_SCRIPT_BYTES {
            return Err(SourceError::InvalidConfig(
                "LX source script exceeds 10 MiB limit".into(),
            ));
        }

        let id = script_id_for_origin(&trimmed_origin);
        let fallback_name = fallback_script_name(&trimmed_origin);
        let meta = parse_script_metadata(&code, &fallback_name);

        let scripts_dir = self.scripts_dir();
        let target_path = self.script_path(&id);
        let code_bytes = code.into_bytes();
        tokio::task::spawn_blocking(move || -> SourceResult<()> {
            std::fs::create_dir_all(&scripts_dir).map_err(|e| {
                SourceError::InvalidConfig(format!("cannot create scripts dir: {e}"))
            })?;
            if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&scripts_dir)
                && tmp.write_all(&code_bytes).is_ok()
                && tmp.persist(&target_path).is_ok()
            {
                return Ok(());
            }
            std::fs::write(&target_path, &code_bytes)
                .map_err(|e| SourceError::InvalidConfig(format!("cannot save LX script: {e}")))
        })
        .await
        .map_err(|e| SourceError::Other(e.to_string()))??;

        let probe_path = self.script_path(&id);
        let runtime_dir = self.runtime_dir.clone();
        let spawned =
            tokio::task::spawn_blocking(move || LxNodeEngine::spawn(&probe_path, &runtime_dir))
                .await
                .map_err(|e| SourceError::Other(e.to_string()))?;

        let (platforms, qualities, last_error) = match spawned {
            Ok(engine) => {
                let platforms = engine.capabilities.platform_list();
                let qualities = engine.capabilities.quality_union();
                self.engines
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(id.clone(), Arc::new(Mutex::new(engine)));
                (platforms, qualities, None)
            }
            Err(err) => {
                self.engines
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                (Vec::new(), Vec::new(), Some(err))
            }
        };

        let stored = StoredLxScript {
            id: id.clone(),
            name: meta.name,
            version: meta.version,
            author: meta.author,
            description: meta.description,
            origin: trimmed_origin,
            enabled: true,
            platforms,
            qualities,
            last_error,
        };
        let info = stored.to_info();
        {
            let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.scripts.iter_mut().find(|s| s.id == id) {
                let was_enabled = existing.enabled;
                *existing = stored;
                existing.enabled = was_enabled;
            } else {
                guard.scripts.push(stored);
            }
            self.persist_manifest(&guard);
        }
        Ok(info)
    }

    pub(crate) async fn import_file(
        self: &Arc<Self>,
        path: &Path,
    ) -> SourceResult<MusidLxScriptInfo> {
        let path_buf = path.to_path_buf();
        let code = tokio::task::spawn_blocking(move || -> SourceResult<String> {
            let meta = std::fs::metadata(&path_buf).map_err(|e| {
                SourceError::InvalidConfig(format!("cannot read {}: {e}", path_buf.display()))
            })?;
            if meta.len() > MAX_SCRIPT_BYTES as u64 {
                return Err(SourceError::InvalidConfig(
                    "LX source script exceeds 10 MiB limit".into(),
                ));
            }
            std::fs::read_to_string(&path_buf).map_err(|e| {
                SourceError::InvalidConfig(format!(
                    "cannot read UTF-8 JS script {}: {e}",
                    path_buf.display()
                ))
            })
        })
        .await
        .map_err(|e| SourceError::Other(e.to_string()))??;
        self.install_script(path.to_string_lossy().into_owned(), code)
            .await
    }

    pub(crate) async fn import_url_or_path(
        self: &Arc<Self>,
        input: &str,
    ) -> SourceResult<MusidLxScriptInfo> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(SourceError::InvalidConfig(
                "Enter a script URL or local file path".into(),
            ));
        }
        if let Some(local) = resolve_local_input_path(trimmed) {
            return self.import_file(&local).await;
        }
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return Err(SourceError::InvalidConfig(
                "URL must start with https:// or http:// (or point to an existing .js file)".into(),
            ));
        }
        let response = self
            .http
            .get(trimmed)
            .send()
            .await
            .map_err(|e| SourceError::Network(format!("failed to download LX script: {e}")))?;
        if !response.status().is_success() {
            return Err(SourceError::Network(format!(
                "script download returned HTTP {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| SourceError::Network(format!("failed reading LX script body: {e}")))?;
        if bytes.len() > MAX_SCRIPT_BYTES {
            return Err(SourceError::InvalidConfig(
                "Downloaded LX script exceeds 10 MiB limit".into(),
            ));
        }
        let code = String::from_utf8(bytes.to_vec()).map_err(|_| {
            SourceError::InvalidConfig("Downloaded file is not valid UTF-8 JavaScript".into())
        })?;
        self.install_script(trimmed.to_owned(), code).await
    }

    pub(crate) async fn reload_script(
        self: &Arc<Self>,
        script_id: &str,
    ) -> SourceResult<MusidLxScriptInfo> {
        let origin = {
            let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .scripts
                .iter()
                .find(|s| s.id == script_id)
                .map(|s| s.origin.clone())
                .ok_or_else(|| SourceError::InvalidConfig("LX source script not found".into()))?
        };
        if origin.starts_with("http://") || origin.starts_with("https://") {
            if let Ok(updated) = self.import_url_or_path(&origin).await {
                return Ok(updated);
            }
        } else if let Some(local) = resolve_local_input_path(&origin)
            && let Ok(updated) = self.import_file(&local).await
        {
            return Ok(updated);
        }
        let cached_path = self.script_path(script_id);
        let code = std::fs::read_to_string(&cached_path).map_err(|e| {
            SourceError::InvalidConfig(format!("cached LX script missing ({}): {e}", origin))
        })?;
        self.install_script(origin, code).await
    }

    pub(crate) async fn import_from_voicefox(
        self: &Arc<Self>,
    ) -> SourceResult<Vec<MusidLxScriptInfo>> {
        let discovered = discover_voicefox_scripts();
        if discovered.is_empty() {
            return Err(SourceError::InvalidConfig(
                "No VoiceFox LX custom source scripts found in ~/.config/voicefox".into(),
            ));
        }
        let mut imported = Vec::with_capacity(discovered.len());
        for (origin, code) in discovered {
            if let Ok(info) = self.install_script(origin, code).await {
                imported.push(info);
            }
        }
        if imported.is_empty() {
            return Err(SourceError::InvalidConfig(
                "Could not initialize any VoiceFox LX source scripts".into(),
            ));
        }
        Ok(imported)
    }

    fn ensure_engine(&self, script_id: &str) -> Result<Arc<Mutex<LxNodeEngine>>, String> {
        if let Some(existing) = self
            .engines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(script_id)
            .cloned()
        {
            return Ok(existing);
        }
        let path = self.script_path(script_id);
        if !path.is_file() {
            return Err("cached LX script file does not exist".to_owned());
        }
        let engine = Arc::new(Mutex::new(LxNodeEngine::spawn(&path, &self.runtime_dir)?));
        self.engines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(script_id.to_owned(), Arc::clone(&engine));
        Ok(engine)
    }

    fn record_runtime_status(
        &self,
        script_id: &str,
        platforms_qualities: Option<(Vec<String>, Vec<String>)>,
        error: Option<String>,
    ) {
        let mut guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.scripts.iter_mut().find(|s| s.id == script_id) {
            let mut changed = entry.last_error != error;
            entry.last_error = error;
            if let Some((platforms, qualities)) = platforms_qualities
                && !platforms.is_empty()
                && (entry.platforms != platforms || entry.qualities != qualities)
            {
                entry.platforms = platforms;
                entry.qualities = qualities;
                changed = true;
            }
            if changed {
                self.persist_manifest(&guard);
            }
        }
    }

    /// Attempts to resolve a playable HTTP(S) `StreamInfo` for `track` across enabled LX scripts
    /// in user-configured priority order.
    pub(crate) async fn resolve_stream(
        self: &Arc<Self>,
        track: &Track,
        requested: StreamQuality,
    ) -> Option<StreamInfo> {
        let platform = lx_platform_of(&track.id.provider)?;
        let active_ids: Vec<String> = {
            let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .scripts
                .iter()
                .filter(|s| {
                    s.enabled
                        && (s.platforms.is_empty() || s.platforms.iter().any(|p| p == platform))
                })
                .map(|s| s.id.clone())
                .collect()
        };
        if active_ids.is_empty() {
            return None;
        }

        let manager = Arc::clone(self);
        let track_clone = track.clone();
        tokio::task::spawn_blocking(move || {
            manager.resolve_stream_blocking(&active_ids, platform, &track_clone, requested)
        })
        .await
        .ok()
        .flatten()
    }

    fn resolve_stream_blocking(
        &self,
        script_ids: &[String],
        platform: &str,
        track: &Track,
        requested: StreamQuality,
    ) -> Option<StreamInfo> {
        for script_id in script_ids {
            let engine = match self.ensure_engine(script_id) {
                Ok(engine) => engine,
                Err(err) => {
                    self.record_runtime_status(script_id, None, Some(err));
                    continue;
                }
            };

            let (supports, declared_qualities, platforms, union_qualities) = {
                let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.capabilities.supports_action(platform, "musicUrl"),
                    guard.capabilities.qualities_for(platform).to_vec(),
                    guard.capabilities.platform_list(),
                    guard.capabilities.quality_union(),
                )
            };
            self.record_runtime_status(script_id, Some((platforms, union_qualities)), None);
            if !supports {
                continue;
            }

            let Some((lx_tier, resolved_quality)) =
                select_lx_quality(requested, &declared_qualities)
            else {
                continue;
            };

            let music_info = build_lx_music_info(track, platform, lx_tier);
            let info = json!({
                "type": lx_tier,
                "musicInfo": music_info,
            });

            let outcome =
                self.call_engine_with_retry(script_id, &engine, "musicUrl", platform, &info);
            match outcome {
                Ok(value) => {
                    if let Some(url) = extract_http_stream_url(&value) {
                        let headers = extract_response_headers(&value);
                        return Some(StreamInfo {
                            url,
                            quality: resolved_quality,
                            format: infer_audio_format(lx_tier),
                            duration: track.duration,
                            expires_at_unix: None,
                            content_length: None,
                            checksum: None,
                            headers,
                            fallback_urls: Vec::new(),
                            index_range: None,
                            init_range: None,
                            max_chunk_size: None,
                            size_is_advisory: false,
                            checksum_algorithm: None,
                            fallback_endpoints: Vec::new(),
                        });
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        script_id = %script_id,
                        platform = %platform,
                        track = %track.title,
                        %error,
                        "LX custom source did not resolve track"
                    );
                }
            }
        }
        None
    }

    /// Attempts to fetch LRC lyrics (+ translation / romanization) via enabled LX scripts that
    /// declare the `lyric` action for the track's platform.
    pub(crate) async fn resolve_lyrics(self: &Arc<Self>, track: &Track) -> Option<LyricDocument> {
        let platform = lx_platform_of(&track.id.provider)?;
        let active_ids: Vec<String> = {
            let guard = self.manifest.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .scripts
                .iter()
                .filter(|s| {
                    s.enabled
                        && (s.platforms.is_empty() || s.platforms.iter().any(|p| p == platform))
                })
                .map(|s| s.id.clone())
                .collect()
        };
        if active_ids.is_empty() {
            return None;
        }
        let manager = Arc::clone(self);
        let track_clone = track.clone();
        tokio::task::spawn_blocking(move || {
            for script_id in &active_ids {
                let Ok(engine) = manager.ensure_engine(script_id) else {
                    continue;
                };
                let supports = {
                    let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
                    guard.capabilities.supports_action(platform, "lyric")
                };
                if !supports {
                    continue;
                }
                let info = json!({
                    "type": "lyric",
                    "musicInfo": build_lx_music_info(&track_clone, platform, "320k"),
                });
                if let Ok(result) =
                    manager.call_engine_with_retry(script_id, &engine, "lyric", platform, &info)
                    && let Some(doc) = parse_lx_lyric_document(&result)
                {
                    return Some(doc);
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
    }

    fn call_engine_with_retry(
        &self,
        script_id: &str,
        engine: &Arc<Mutex<LxNodeEngine>>,
        action: &str,
        platform: &str,
        info: &Value,
    ) -> Result<Value, String> {
        let first = {
            let guard = engine.lock().unwrap_or_else(|e| e.into_inner());
            guard.call_action(action, platform, info)
        };
        let err = match first {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        if !is_engine_transport_failure(&err) {
            return Err(err);
        }
        let script_path = self.script_path(script_id);
        let restarted = LxNodeEngine::spawn(&script_path, &self.runtime_dir)?;
        let mut guard = engine.lock().unwrap_or_else(|e| e.into_inner());
        *guard = restarted;
        guard.call_action(action, platform, info)
    }
}

fn resolve_local_input_path(input: &str) -> Option<PathBuf> {
    let raw = input.strip_prefix("file://").unwrap_or(input);
    let candidate = if let Some(rel) = raw.strip_prefix("~/") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rel))?
    } else {
        PathBuf::from(raw)
    };
    candidate.is_file().then_some(candidate)
}

/// Discovers existing LX scripts configured in `~/.config/voicefox/config.toml` and cached under
/// `~/.config/voicefox/sources/` so VoiceFox users can import their working scripts in one click.
fn discover_voicefox_scripts() -> Vec<(String, String)> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let vf_dir = home.join(".config").join("voicefox");
    let sources_dir = vf_dir.join("sources");
    let mut out = Vec::new();
    let mut seen_hashes = std::collections::HashSet::new();

    if let Ok(config_text) = std::fs::read_to_string(vf_dir.join("config.toml")) {
        for origin in extract_voicefox_js_sources(&config_text) {
            if let Some(local) = resolve_local_input_path(&origin) {
                if let Ok(code) = std::fs::read_to_string(&local)
                    && !code.trim().is_empty()
                {
                    seen_hashes.insert(script_id_for_origin(&origin));
                    out.push((origin, code));
                }
                continue;
            }
            let hash = script_id_for_origin(&origin);
            let cached = sources_dir.join(format!("{hash}.js"));
            if let Ok(code) = std::fs::read_to_string(&cached)
                && !code.trim().is_empty()
            {
                seen_hashes.insert(hash);
                out.push((origin, code));
            }
        }
    }

    if out.is_empty()
        && let Ok(entries) = std::fs::read_dir(&sources_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("js") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            if seen_hashes.contains(&stem) {
                continue;
            }
            if let Ok(code) = std::fs::read_to_string(&path)
                && code.contains("EVENT_NAMES")
            {
                out.push((path.to_string_lossy().into_owned(), code));
            }
        }
    }
    out
}

fn extract_voicefox_js_sources(toml_text: &str) -> Vec<String> {
    let mut in_array = false;
    let mut items = Vec::new();
    for line in toml_text.lines() {
        let code = line.split('#').next().unwrap_or("").trim();
        if !in_array {
            if let Some(rest) = code.strip_prefix("js_sources") {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    in_array = true;
                    collect_quoted_strings(after_eq, &mut items);
                    if after_eq.contains(']') {
                        break;
                    }
                }
            }
        } else {
            collect_quoted_strings(code, &mut items);
            if code.contains(']') {
                break;
            }
        }
    }
    items
}

fn collect_quoted_strings(segment: &str, out: &mut Vec<String>) {
    let mut parts = segment.split('"');
    let _ = parts.next();
    while let Some(quoted) = parts.next() {
        if parts.next().is_none() {
            break;
        }
        let val = quoted.trim();
        if !val.is_empty() {
            out.push(val.to_owned());
        }
    }
}

fn select_lx_quality(
    requested: StreamQuality,
    declared: &[String],
) -> Option<(&'static str, StreamQuality)> {
    let candidates: &[(&str, StreamQuality)] = match requested {
        StreamQuality::HiRes => &[
            ("flac24bit", StreamQuality::HiRes),
            ("hires", StreamQuality::HiRes),
            ("flac", StreamQuality::Lossless),
            ("320k", StreamQuality::High),
            ("128k", StreamQuality::Low),
        ],
        StreamQuality::Lossless => &[
            ("flac", StreamQuality::Lossless),
            ("320k", StreamQuality::High),
            ("128k", StreamQuality::Low),
        ],
        StreamQuality::High => &[("320k", StreamQuality::High), ("128k", StreamQuality::Low)],
        StreamQuality::Standard | StreamQuality::Low | StreamQuality::Unknown => {
            &[("128k", StreamQuality::Low)]
        }
    };
    if declared.is_empty() {
        return candidates.first().copied();
    }
    candidates
        .iter()
        .find(|(tier, _)| declared.iter().any(|d| d.eq_ignore_ascii_case(tier)))
        .copied()
}

fn infer_audio_format(lx_tier: &str) -> AudioFormat {
    match lx_tier {
        "flac" | "flac24bit" | "hires" => AudioFormat::Flac,
        "320k" | "128k" => AudioFormat::Mp3,
        _ => AudioFormat::Unknown,
    }
}

/// Builds a full LX Music Desktop-compatible `musicInfo` payload from a `musid_dli::Track`.
pub(crate) fn build_lx_music_info(track: &Track, platform: &str, requested_tier: &str) -> Value {
    let mut info = serde_json::Map::new();
    for (key, value) in &track.extra {
        info.insert(key.clone(), Value::String(value.clone()));
    }

    let raw_id = track.id.id.trim();
    let songmid = match platform {
        "kw" => track
            .extra
            .get("rid")
            .map(String::as_str)
            .unwrap_or(raw_id)
            .strip_prefix("MUSIC_")
            .unwrap_or(raw_id)
            .to_owned(),
        "mg" => track
            .extra
            .get("copyrightId")
            .cloned()
            .unwrap_or_else(|| raw_id.to_owned()),
        _ => raw_id.to_owned(),
    };

    info.insert("songmid".into(), Value::String(songmid.clone()));
    info.entry("id")
        .or_insert_with(|| Value::String(songmid.clone()));
    info.entry("songId")
        .or_insert_with(|| Value::String(raw_id.to_owned()));

    if platform == "tx" {
        let media_mid = track
            .extra
            .get("strMediaMid")
            .cloned()
            .unwrap_or_else(|| songmid.clone());
        info.insert("strMediaMid".into(), Value::String(media_mid.clone()));
        info.insert("mediaId".into(), Value::String(media_mid));
    } else if platform == "mg" {
        info.insert("copyrightId".into(), Value::String(songmid));
        if let Some(content_id) = track.extra.get("contentId") {
            info.insert("contentId".into(), Value::String(content_id.clone()));
        }
    }

    let kugou_tier_hash = |tier: &str| -> Option<&str> {
        let key = match tier {
            "flac24bit" | "hires" => "ResFileHash",
            "flac" => "SQFileHash",
            "320k" => "HQFileHash",
            _ => "FileHash",
        };
        track
            .extra
            .get(key)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
    };
    let primary_hash = kugou_tier_hash(requested_tier)
        .or_else(|| track.extra.get("hash").map(String::as_str))
        .or_else(|| kugou_tier_hash("flac"))
        .or_else(|| kugou_tier_hash("320k"))
        .or_else(|| kugou_tier_hash("128k"));
    if let Some(hash) = primary_hash {
        info.insert("hash".into(), Value::String(hash.to_owned()));
    }

    info.insert("name".into(), Value::String(track.title.clone()));
    info.insert("singer".into(), Value::String(track.artists.join("、")));
    let album_name = track.album.clone().unwrap_or_default();
    let album_id = track
        .album_id
        .clone()
        .or_else(|| track.extra.get("album_id").cloned())
        .unwrap_or_default();
    info.insert("albumName".into(), Value::String(album_name));
    info.insert("albumId".into(), Value::String(album_id));

    let secs = track.duration.map_or(0, |d| d.as_secs());
    info.insert(
        "interval".into(),
        Value::String(format!("{:02}:{:02}", secs / 60, secs % 60)),
    );
    info.insert("_interval".into(), Value::Number(secs.into()));
    info.insert("source".into(), Value::String(platform.to_owned()));

    let mut types = Vec::new();
    let mut types_map = serde_json::Map::new();
    for tier in ["128k", "320k", "flac", "flac24bit"] {
        let mut entry = serde_json::Map::new();
        entry.insert("size".into(), Value::Null);
        if let Some(hash) = kugou_tier_hash(tier) {
            entry.insert("hash".into(), Value::String(hash.to_owned()));
        }
        let mut arr_item = entry.clone();
        arr_item.insert("type".into(), Value::String(tier.to_owned()));
        types.push(Value::Object(arr_item));
        types_map.insert(tier.to_owned(), Value::Object(entry));
    }
    info.insert("types".into(), Value::Array(types));
    info.insert("_types".into(), Value::Object(types_map));
    info.insert("typeUrl".into(), Value::Object(serde_json::Map::new()));
    info.entry("otherSource").or_insert(Value::Null);
    info.entry("lrc").or_insert(Value::Null);

    if let Some(ref cover) = track.artwork_url {
        info.entry("img")
            .or_insert_with(|| Value::String(cover.clone()));
        info.entry("picUrl")
            .or_insert_with(|| Value::String(cover.clone()));
    }

    Value::Object(info)
}

fn extract_http_stream_url(result: &Value) -> Option<String> {
    let url = result
        .as_str()
        .or_else(|| result.get("url").and_then(Value::as_str))
        .or_else(|| {
            result
                .get("data")
                .and_then(|d| d.get("url"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))?;
    Some(url.to_owned())
}

fn extract_response_headers(result: &Value) -> Vec<(String, String)> {
    result
        .get("headers")
        .or_else(|| result.get("data").and_then(|d| d.get("headers")))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_lx_lyric_document(result: &Value) -> Option<LyricDocument> {
    let data = result.get("data").unwrap_or(result);
    let original = data
        .get("lyric")
        .and_then(Value::as_str)
        .or_else(|| result.as_str())
        .unwrap_or_default();
    if original.trim().is_empty() {
        return None;
    }
    let translation = data
        .get("tlyric")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let romanization = data
        .get("rlyric")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    Some(LyricDocument {
        format: LyricFormat::Lrc,
        lines: parse_lrc_lines(original),
        original: original.to_owned(),
        translation,
        romanization,
    })
}

fn parse_lrc_lines(raw: &str) -> Vec<LyricLine> {
    raw.lines()
        .filter_map(|line| {
            let end = line.find(']')?;
            let tag = line.get(1..end)?;
            let (m, s) = tag.split_once(':')?;
            let minutes: u64 = m.parse().ok()?;
            let seconds: f64 = s.parse().ok()?;
            Some(LyricLine {
                start_ms: minutes
                    .saturating_mul(60_000)
                    .saturating_add((seconds * 1000.0) as u64),
                end_ms: None,
                text: line.get(end + 1..)?.to_owned(),
                translations: BTreeMap::new(),
                romanization: None,
                words: Vec::new(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use musid_dli::TrackId;

    fn test_track(provider: &str, id: &str, title: &str) -> Track {
        Track {
            id: TrackId::new(provider, id),
            title: title.to_owned(),
            artists: Vec::new(),
            album: None,
            album_id: None,
            duration: None,
            artwork_url: None,
            isrc: None,
            available_qualities: Vec::new(),
            audio: None,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn parses_lx_header_comments_cleanly() {
        let script = r#"/*!
 * @name 六音自定义音源
 * @description 支持无损与高音质解析
 * @version v1.2.0
 * @author sixyin
 */
const { EVENT_NAMES, on, send } = globalThis.lx;
"#;
        let meta = parse_script_metadata(script, "fallback");
        assert_eq!(meta.name, "六音自定义音源");
        assert_eq!(meta.version, "v1.2.0");
        assert_eq!(meta.author, "sixyin");
        assert_eq!(meta.description, "支持无损与高音质解析");
    }

    #[test]
    fn builds_platform_specific_music_info_fields() {
        let mut kg = test_track("kugou", "998877", "测试歌曲");
        kg.artists = vec!["歌手A".into(), "歌手B".into()];
        kg.duration = Some(Duration::from_secs(215));
        kg.extra.insert("FileHash".into(), "hash128".into());
        kg.extra.insert("SQFileHash".into(), "hashflac".into());
        let info = build_lx_music_info(&kg, "kg", "flac");
        assert_eq!(info["hash"], "hashflac");
        assert_eq!(info["_types"]["flac"]["hash"], "hashflac");
        assert_eq!(info["_types"]["128k"]["hash"], "hash128");
        assert_eq!(info["interval"], "03:35");

        let mut kw = test_track("kuwo", "MUSIC_228908", "晴天");
        kw.extra.insert("rid".into(), "MUSIC_228908".into());
        let kw_info = build_lx_music_info(&kw, "kw", "320k");
        assert_eq!(kw_info["songmid"], "228908");

        let mut mg = test_track("migu", "3790007", "稻香");
        mg.extra.insert("copyrightId".into(), "60054701923".into());
        let mg_info = build_lx_music_info(&mg, "mg", "320k");
        assert_eq!(mg_info["copyrightId"], "60054701923");
        assert_eq!(mg_info["songmid"], "60054701923");
    }

    #[tokio::test]
    async fn node_sandbox_runs_lx_script_end_to_end() {
        if !node_capabilities().available {
            return;
        }
        let temp = tempfile::tempdir().expect("tempdir");
        let manager = Arc::new(LxSourceManager::in_dir(temp.path()));

        let script = r#"/*!
 * @name Musid Test LX Source
 * @version 2.1.0
 * @author Musid
 */
const { EVENT_NAMES, on, send, utils } = globalThis.lx;
on(EVENT_NAMES.request, ({ source, action, info }) => {
    if (action === 'musicUrl') {
        const sig = utils.crypto.md5(`${source}:${info.musicInfo.songmid}:${info.type}`);
        return Promise.resolve(`https://cdn.example.test/audio/${source}/${info.musicInfo.songmid}.${info.type}?sig=${sig}`);
    }
    if (action === 'lyric') {
        return Promise.resolve({
            lyric: '[00:01.00]测试洛雪歌词\n',
            tlyric: '[00:01.00]LX Lyric Test\n',
        });
    }
    return Promise.reject(new Error('unsupported'));
});
send(EVENT_NAMES.inited, {
    status: true,
    sources: {
        wy: { name: 'wy', type: 'music', actions: ['musicUrl', 'lyric'], qualitys: ['128k', '320k', 'flac'] },
        kg: { name: 'kg', type: 'music', actions: ['musicUrl'], qualitys: ['128k', '320k'] },
    },
});
"#;
        let script_file = temp.path().join("test-lx.js");
        std::fs::write(&script_file, script).expect("write test script");

        let info = manager
            .import_file(&script_file)
            .await
            .expect("import script");
        assert_eq!(info.name, "Musid Test LX Source");
        assert_eq!(info.version, "2.1.0");
        assert_eq!(info.platforms, vec!["wy", "kg"]);
        assert_eq!(info.qualities, vec!["128k", "320k", "flac"]);
        assert!(info.last_error.is_none());

        let track = test_track("netease", "186016", "晴天");
        let stream = manager
            .resolve_stream(&track, StreamQuality::Lossless)
            .await
            .expect("resolve stream via LX");
        assert!(
            stream
                .url
                .starts_with("https://cdn.example.test/audio/wy/186016.flac?sig="),
            "unexpected stream url: {}",
            stream.url
        );
        assert_eq!(stream.quality, StreamQuality::Lossless);

        let lyric = manager
            .resolve_lyrics(&track)
            .await
            .expect("resolve lyric via LX");
        assert!(lyric.original.contains("测试洛雪歌词"));
        assert_eq!(
            lyric.translation.as_deref(),
            Some("[00:01.00]LX Lyric Test\n")
        );

        let state = manager.remove_script(&info.id).expect("remove script");
        assert!(state.scripts.is_empty());
    }
}
