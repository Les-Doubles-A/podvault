use crate::studio::model::{Source, SourceKind};
use chrono::Utc;
use encoding_rs::Encoding;
use quick_xml::events::Event;
use quick_xml::Reader;
use scraper::{Html, Node, Selector};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::time::Duration;
use url::{Host, Url};
use zip::ZipArchive;

pub const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024; // 50 Mo
pub const MAX_DOCX_XML_BYTES: u64 = 25 * 1024 * 1024; // 25 Mo décompressés max
pub const MAX_TEXT_CHARS: usize = 2_000_000; // 2 000 000 caractères max
pub const MAX_WEB_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 Mo max
pub const WEB_TIMEOUT_SECS: u64 = 15;
pub const MAX_WEB_REDIRECTS: usize = 5;

const USER_AGENT: &str = concat!("PodVault/", env!("CARGO_PKG_VERSION"), " (https://github.com/Les-Doubles-A/podvault)");
const FORBIDDEN_IP_MESSAGE: &str =
    "Adresse locale ou privée refusée pour des raisons de sécurité.";

const HTML_SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "canvas", "iframe", "nav", "header",
    "footer", "aside",
];

const HTML_BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "main",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "li",
    "ul",
    "ol",
    "tr",
    "table",
    "blockquote",
    "pre",
    "hr",
    "dt",
    "dd",
    "figcaption",
];

// --- Constructeurs publics ---

pub fn from_pasted_text(title: &str, text: &str) -> Result<Source, String> {
    let content = normalize_and_validate_text(text)?;
    let clean_title = title.trim();
    let final_title = if clean_title.is_empty() {
        "Texte collé".to_string()
    } else {
        clean_title.to_string()
    };
    Ok(make_source(
        SourceKind::Text,
        final_title,
        "saisie".to_string(),
        content,
    ))
}

pub fn from_topic(topic: &str, extra_context: Option<&str>) -> Result<Source, String> {
    let clean_topic = topic.trim();
    if clean_topic.is_empty() {
        return Err("Le sujet ne peut pas être vide.".to_string());
    }
    let combined = match extra_context.map(str::trim).filter(|s| !s.is_empty()) {
        Some(ctx) => format!("{clean_topic}\n\n{ctx}"),
        None => clean_topic.to_string(),
    };
    let content = normalize_and_validate_text(&combined)?;
    Ok(make_source(
        SourceKind::Topic,
        clean_topic.to_string(),
        "sujet".to_string(),
        content,
    ))
}

pub fn from_text_file(path: &Path) -> Result<Source, String> {
    let bytes = read_file_bounded(path, MAX_FILE_BYTES)?;
    let decoded = decode_text_bytes(&bytes);
    let content = normalize_and_validate_text(&decoded)?;
    Ok(make_source(
        SourceKind::TextFile,
        title_from_path(path),
        path.to_string_lossy().into_owned(),
        content,
    ))
}

pub fn from_pdf_file(path: &Path) -> Result<Source, String> {
    let bytes = read_file_bounded(path, MAX_FILE_BYTES)?;
    let content = extract_pdf_text_from_bytes(&bytes)?;
    Ok(make_source(
        SourceKind::Pdf,
        title_from_path(path),
        path.to_string_lossy().into_owned(),
        content,
    ))
}

pub fn from_docx_file(path: &Path) -> Result<Source, String> {
    check_file_size(path, MAX_FILE_BYTES)?;
    let file = File::open(path)
        .map_err(|e| format!("Impossible d'ouvrir le fichier DOCX : {e}"))?;
    let content = extract_docx_text_from_reader(file)?;
    Ok(make_source(
        SourceKind::Docx,
        title_from_path(path),
        path.to_string_lossy().into_owned(),
        content,
    ))
}

pub fn from_file(path: &Path) -> Result<Source, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "md" | "markdown" => from_text_file(path),
        "pdf" => from_pdf_file(path),
        "docx" => from_docx_file(path),
        _ => Err(format!(
            "Format de fichier non pris en charge (« .{ext} »). Formats acceptés : TXT, MD, PDF, DOCX."
        )),
    }
}

pub fn from_web_url(raw_url: &str) -> Result<Source, String> {
    let fetcher = UreqFetcher::new(SafeResolver::system());
    fetch_web_source(raw_url, &fetcher)
}

// --- Encodage texte ---

/// Décode des octets texte : UTF-8 (avec ou sans BOM), UTF-16 LE/BE avec BOM,
/// puis repli sur Windows-1252.
pub fn decode_text_bytes(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return match std::str::from_utf8(rest) {
            Ok(s) => s.to_string(),
            Err(_) => encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(rest)
                .0
                .into_owned(),
        };
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return encoding_rs::UTF_16LE
            .decode_without_bom_handling(rest)
            .0
            .into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return encoding_rs::UTF_16BE
            .decode_without_bom_handling(rest)
            .0
            .into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    encoding_rs::WINDOWS_1252
        .decode_without_bom_handling(bytes)
        .0
        .into_owned()
}

// --- Extraction PDF ---

pub fn extract_pdf_text_from_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Le fichier PDF dépasse la taille maximale autorisée de 50 Mo.".to_string());
    }
    if bytes.is_empty() {
        return Err("Le fichier PDF est vide.".to_string());
    }

    let extracted = catch_unwind(AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(bytes)
    }))
    .map_err(|_| {
        "Impossible de lire ce fichier PDF : le document semble corrompu ou mal formé.".to_string()
    })?
    .map_err(|_| "Impossible d'extraire le texte de ce fichier PDF.".to_string())?;

    let normalized = normalize_line_endings(&extracted);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(
            "Ce PDF ne contient aucun texte extractible (il s'agit probablement d'un document scanné sans couche texte)."
                .to_string(),
        );
    }
    validate_text_length(trimmed)?;
    Ok(trimmed.to_string())
}

// --- Extraction DOCX ---

#[cfg(test)]
pub fn extract_docx_text_from_bytes(bytes: &[u8]) -> Result<String, String> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Le fichier DOCX dépasse la taille maximale autorisée de 50 Mo.".to_string());
    }
    extract_docx_text_from_reader(io::Cursor::new(bytes))
}

pub fn extract_docx_text_from_reader<R: Read + Seek>(reader: R) -> Result<String, String> {
    extract_docx_text_with_limit(reader, MAX_DOCX_XML_BYTES)
}

fn extract_docx_text_with_limit<R: Read + Seek>(
    reader: R,
    max_xml_bytes: u64,
) -> Result<String, String> {
    let mut archive = ZipArchive::new(reader)
        .map_err(|_| "Le fichier DOCX est invalide ou corrompu (archive ZIP illisible).".to_string())?;

    let entry = archive.by_name("word/document.xml").map_err(|_| {
        "Le fichier DOCX est incomplet : « word/document.xml » est introuvable.".to_string()
    })?;

    if entry.size() > max_xml_bytes {
        return Err(
            "Le contenu XML du document DOCX dépasse la limite de taille décompressée autorisée."
                .to_string(),
        );
    }

    let xml_bytes = read_bounded(
        entry,
        max_xml_bytes,
        "Le contenu XML du document DOCX dépasse la limite de taille décompressée autorisée.",
    )?;

    let xml_text = std::str::from_utf8(&xml_bytes)
        .map_err(|_| "Le fichier « word/document.xml » du DOCX n'est pas en UTF-8 valide.".to_string())?;

    parse_docx_document_xml(xml_text)
}

fn local_xml_name(raw: &str) -> &str {
    match raw.rsplit_once(':') {
        Some((_, local)) => local,
        None => raw,
    }
}

fn resolve_named_xml_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => None,
    }
}

fn parse_docx_document_xml(xml: &str) -> Result<String, String> {
    let mut reader = Reader::from_str(xml);
    let mut output = String::new();
    let mut current_para = String::new();
    let mut in_text = false;
    let mut deleted_depth: usize = 0;

    // Piles pour supporter proprement les tableaux (y compris imbriqués)
    let mut row_stack: Vec<Vec<String>> = Vec::new();
    let mut cell_stack: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;

    let push_str_bounded =
        |target: &mut String, s: &str, count: &mut usize| -> Result<(), String> {
            let added = s.chars().count();
            *count += added;
            if *count > MAX_TEXT_CHARS {
                return Err(format!(
                    "Le texte extrait dépasse la limite autorisée de {MAX_TEXT_CHARS} caractères."
                ));
            }
            target.push_str(s);
            Ok(())
        };

    let push_char_bounded = |target: &mut String, ch: char, count: &mut usize| -> Result<(), String> {
        *count += 1;
        if *count > MAX_TEXT_CHARS {
            return Err(format!(
                "Le texte extrait dépasse la limite autorisée de {MAX_TEXT_CHARS} caractères."
            ));
        }
        target.push(ch);
        Ok(())
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match local_xml_name(e.name().as_ref()) {
                "del" | "instrText" => deleted_depth += 1,
                "t" if deleted_depth == 0 => in_text = true,
                "tab" if deleted_depth == 0 => {
                    push_char_bounded(&mut current_para, '\t', &mut total_chars)?;
                }
                "br" | "cr" if deleted_depth == 0 => {
                    push_char_bounded(&mut current_para, '\n', &mut total_chars)?;
                }
                "tr" => row_stack.push(Vec::new()),
                "tc" => cell_stack.push(String::new()),
                "p" => current_para.clear(),
                _ => {}
            },
            Ok(Event::Empty(e)) => match local_xml_name(e.name().as_ref()) {
                "tab" if deleted_depth == 0 => {
                    push_char_bounded(&mut current_para, '\t', &mut total_chars)?;
                }
                "br" | "cr" if deleted_depth == 0 => {
                    push_char_bounded(&mut current_para, '\n', &mut total_chars)?;
                }
                "tc" => {
                    if let Some(row) = row_stack.last_mut() {
                        row.push(String::new());
                    }
                }
                _ => {}
            },
            Ok(Event::End(e)) => match local_xml_name(e.name().as_ref()) {
                "del" | "instrText" => deleted_depth = deleted_depth.saturating_sub(1),
                "t" => in_text = false,
                "p" => {
                    let para = current_para.trim_end_matches(' ');
                    if let Some(cell) = cell_stack.last_mut() {
                        if !para.is_empty() {
                            if !cell.is_empty() {
                                cell.push('\n');
                            }
                            cell.push_str(para);
                        }
                    } else if !para.is_empty() {
                        if !output.is_empty() {
                            output.push('\n');
                        }
                        output.push_str(para);
                    }
                    current_para.clear();
                }
                "tc" => {
                    if let Some(cell) = cell_stack.pop() {
                        if let Some(row) = row_stack.last_mut() {
                            row.push(cell.trim().to_string());
                        } else if !cell.trim().is_empty() {
                            if !output.is_empty() {
                                output.push('\n');
                            }
                            output.push_str(cell.trim());
                        }
                    }
                }
                "tr" => {
                    if let Some(row) = row_stack.pop() {
                        let line = row.join("\t");
                        if !line.trim().is_empty() {
                            if let Some(parent_cell) = cell_stack.last_mut() {
                                if !parent_cell.is_empty() {
                                    parent_cell.push('\n');
                                }
                                parent_cell.push_str(&line);
                            } else {
                                if !output.is_empty() {
                                    output.push('\n');
                                }
                                output.push_str(&line);
                            }
                        }
                    }
                }
                _ => {}
            },
            Ok(Event::Text(e)) if in_text && deleted_depth == 0 => {
                let text = e.xml10_content();
                push_str_bounded(&mut current_para, &text, &mut total_chars)?;
            }
            Ok(Event::CData(e)) if in_text && deleted_depth == 0 => {
                let text = e.xml10_content();
                push_str_bounded(&mut current_para, &text, &mut total_chars)?;
            }
            Ok(Event::GeneralRef(e)) if in_text && deleted_depth == 0 => {
                if let Ok(Some(ch)) = e.resolve_char_ref() {
                    push_char_bounded(&mut current_para, ch, &mut total_chars)?;
                } else if let Some(ch) = resolve_named_xml_entity(&e) {
                    push_char_bounded(&mut current_para, ch, &mut total_chars)?;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => {
                return Err("Le contenu XML du document DOCX est mal formé.".to_string());
            }
            _ => {}
        }
    }

    normalize_and_validate_text(&output)
}

// --- Sécurité SSRF & Résolution DNS ---

pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => is_forbidden_ipv6(v6),
    }
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    // 0.0.0.0/8 (non spécifiée / réseau courant)
    if a == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918)
    if a == 10 {
        return true;
    }
    // 100.64.0.0/10 (CGNAT RFC 6598)
    if a == 100 && (b & 0b1100_0000) == 64 {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local / métadonnées cloud)
    if a == 169 && b == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918)
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    // 192.0.0.0/24 (assignations IETF) et 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918)
    if a == 192 && b == 168 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return true;
    }
    // 198.51.100.0/24 (TEST-NET-2) et 203.0.113.0/24 (TEST-NET-3)
    if (a == 198 && b == 51 && c == 100) || (a == 203 && b == 0 && c == 113) {
        return true;
    }
    // 224.0.0.0/4 (multicast) et 240.0.0.0/4 (réservé + broadcast 255.255.255.255)
    if a >= 224 {
        return true;
    }
    false
}

fn is_forbidden_ipv6(ip: Ipv6Addr) -> bool {
    // IPv4 mappée en IPv6 (::ffff:a.b.c.d)
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_forbidden_ipv4(v4);
    }
    let seg = ip.segments();
    // Non spécifiée (::) et loopback (::1)
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    // IPv4-compatible dépréciée (::a.b.c.d)
    if seg[0] == 0 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 && seg[4] == 0 && seg[5] == 0 {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(v4);
    }
    // NAT64 well-known prefix (64:ff9b::/96)
    if seg[0] == 0x0064
        && seg[1] == 0xff9b
        && seg[2] == 0
        && seg[3] == 0
        && seg[4] == 0
        && seg[5] == 0
    {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return is_forbidden_ipv4(v4);
    }
    // ULA (fc00::/7)
    if (seg[0] & 0xfe00) == 0xfc00 {
        return true;
    }
    // Link-local (fe80::/10) et site-local déprécié (fec0::/10)
    if (seg[0] & 0xffc0) == 0xfe80 || (seg[0] & 0xffc0) == 0xfec0 {
        return true;
    }
    // Multicast (ff00::/8)
    if ip.is_multicast() {
        return true;
    }
    // Documentation (2001:db8::/32)
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return true;
    }
    // Discard prefix (100::/64)
    if seg[0] == 0x0100 && seg[1] == 0 && seg[2] == 0 && seg[3] == 0 {
        return true;
    }
    false
}

pub fn validate_web_url(raw_url: &str) -> Result<Url, String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("L'URL ne peut pas être vide.".to_string());
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| "URL invalide. Utilisez une adresse commençant par http:// ou https://.".to_string())?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "Protocole non autorisé (« {other} »). Seuls http et https sont acceptés."
            ));
        }
    }

    match parsed.host() {
        None => return Err("URL invalide : nom d'hôte manquant.".to_string()),
        Some(Host::Ipv4(v4)) if is_forbidden_ip(IpAddr::V4(v4)) => {
            return Err(FORBIDDEN_IP_MESSAGE.to_string());
        }
        Some(Host::Ipv6(v6)) if is_forbidden_ip(IpAddr::V6(v6)) => {
            return Err(FORBIDDEN_IP_MESSAGE.to_string());
        }
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower.is_empty() || lower == "localhost" || lower.ends_with(".localhost") {
                return Err(FORBIDDEN_IP_MESSAGE.to_string());
            }
        }
        Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => {}
    }

    Ok(parsed)
}

trait DnsLookup: Send + Sync + std::fmt::Debug + 'static {
    fn lookup(&self, netloc: &str) -> io::Result<Vec<SocketAddr>>;
}

#[derive(Debug, Clone, Copy)]
struct SystemDnsLookup;

impl DnsLookup for SystemDnsLookup {
    fn lookup(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
        netloc.to_socket_addrs().map(|iter| iter.collect())
    }
}

/// Résolveur ureq personnalisé qui filtre et rejette toute adresse locale/privée
/// sur la liste exacte d'adresses réellement utilisées pour la connexion (anti DNS rebinding).
#[derive(Debug, Clone)]
struct SafeResolver<L: DnsLookup = SystemDnsLookup> {
    lookup: L,
}

impl SafeResolver<SystemDnsLookup> {
    fn system() -> Self {
        Self {
            lookup: SystemDnsLookup,
        }
    }
}

impl<L: DnsLookup> SafeResolver<L> {
    #[cfg(test)]
    fn with_lookup(lookup: L) -> Self {
        Self { lookup }
    }
}

impl<L: DnsLookup> ureq::Resolver for SafeResolver<L> {
    fn resolve(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
        let addrs = self.lookup.lookup(netloc)?;
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Impossible de résoudre le nom de domaine.",
            ));
        }
        if addrs.iter().any(|addr| is_forbidden_ip(addr.ip())) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                FORBIDDEN_IP_MESSAGE,
            ));
        }
        Ok(addrs)
    }
}

// --- Client HTTP avec redirections contrôlées ---

struct HttpResponseData {
    status: u16,
    location: Option<String>,
    content_type: Option<String>,
    body: Vec<u8>,
}

trait HttpFetcher {
    fn get_once(&self, url: &Url) -> Result<HttpResponseData, String>;
}

struct UreqFetcher<L: DnsLookup> {
    agent: ureq::Agent,
    _marker: std::marker::PhantomData<L>,
}

impl<L: DnsLookup> UreqFetcher<L> {
    fn new(resolver: SafeResolver<L>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(WEB_TIMEOUT_SECS))
            .resolver(resolver)
            .build();
        Self {
            agent,
            _marker: std::marker::PhantomData,
        }
    }
}

impl<L: DnsLookup> HttpFetcher for UreqFetcher<L> {
    fn get_once(&self, url: &Url) -> Result<HttpResponseData, String> {
        let call_result = self
            .agent
            .get(url.as_str())
            .set("User-Agent", USER_AGENT)
            .set(
                "Accept",
                "text/html,application/xhtml+xml,text/plain;q=0.9,*/*;q=0.1",
            )
            .call();

        let resp = match call_result {
            Ok(r) => r,
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!(
                    "Le serveur distant a répondu avec une erreur HTTP {code}."
                ));
            }
            Err(ureq::Error::Transport(t)) => {
                let msg = t.to_string();
                if msg.contains(FORBIDDEN_IP_MESSAGE) {
                    return Err(FORBIDDEN_IP_MESSAGE.to_string());
                }
                return Err(format!("Impossible de récupérer la page web : {msg}"));
            }
        };

        let status = resp.status();
        let location = resp.header("Location").map(|s| s.to_string());
        let content_type = resp.header("Content-Type").map(|s| s.to_string());

        if is_redirect_status(status) {
            return Ok(HttpResponseData {
                status,
                location,
                content_type,
                body: Vec::new(),
            });
        }

        // Ne jamais se fier à Content-Length : lecture strictement bornée à 10 Mo.
        let body = read_bounded(
            resp.into_reader(),
            MAX_WEB_BODY_BYTES as u64,
            "La page web dépasse la taille maximale autorisée de 10 Mo.",
        )?;

        Ok(HttpResponseData {
            status,
            location,
            content_type,
            body,
        })
    }
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn fetch_web_source<F: HttpFetcher>(raw_url: &str, fetcher: &F) -> Result<Source, String> {
    let mut current_url = validate_web_url(raw_url)?;

    for redirect_count in 0..=MAX_WEB_REDIRECTS {
        let resp = fetcher.get_once(&current_url)?;

        if is_redirect_status(resp.status) {
            if redirect_count == MAX_WEB_REDIRECTS {
                return Err(format!(
                    "Trop de redirections (maximum {MAX_WEB_REDIRECTS})."
                ));
            }
            let Some(loc) = resp.location.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err("Redirection HTTP invalide : en-tête Location manquant.".to_string());
            };
            let next = current_url
                .join(loc)
                .map_err(|_| "URL de redirection invalide.".to_string())?;
            current_url = validate_web_url(next.as_str())?;
            continue;
        }

        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "Le serveur distant a répondu avec un statut HTTP {}.",
                resp.status
            ));
        }

        if resp.body.len() > MAX_WEB_BODY_BYTES {
            return Err("La page web dépasse la taille maximale autorisée de 10 Mo.".to_string());
        }

        let (mime, header_charset) = parse_content_type(resp.content_type.as_deref());
        let (title_opt, content) = match mime.as_deref() {
            Some("text/html") | Some("application/xhtml+xml") => {
                extract_html_content(&resp.body, header_charset.as_deref())?
            }
            Some("text/plain") => {
                let decoded = decode_web_bytes(&resp.body, header_charset.as_deref(), false);
                let normalized = normalize_and_validate_text(&decoded)?;
                (None, normalized)
            }
            Some(other) => {
                return Err(format!(
                    "Type de contenu non pris en charge (« {other} »). Seules les pages HTML ou texte sont acceptées."
                ));
            }
            None => {
                return Err(
                    "Type de contenu manquant. Seules les pages HTML ou texte sont acceptées."
                        .to_string(),
                );
            }
        };

        let title = title_opt
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| fallback_web_title(&current_url));

        return Ok(make_source(
            SourceKind::Web,
            title,
            current_url.to_string(),
            content,
        ));
    }

    Err(format!(
        "Trop de redirections (maximum {MAX_WEB_REDIRECTS})."
    ))
}

fn parse_content_type(header: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = header else {
        return (None, None);
    };
    let mut parts = raw.split(';');
    let mime = parts
        .next()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let mut charset = None;
    for param in parts {
        let param = param.trim();
        if let Some((key, val)) = param.split_once('=') {
            if key.trim().eq_ignore_ascii_case("charset") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    charset = Some(cleaned.to_string());
                }
            }
        }
    }
    (mime, charset)
}

fn fallback_web_title(url: &Url) -> String {
    match url.host_str() {
        Some(host) if url.path() != "/" && !url.path().is_empty() => {
            format!("{host}{}", url.path())
        }
        Some(host) => host.to_string(),
        None => url.to_string(),
    }
}

// --- Extraction HTML & respect du charset ---

pub fn extract_html_content(
    bytes: &[u8],
    header_charset: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let decoded = decode_web_bytes(bytes, header_charset, true);
    let document = Html::parse_document(&decoded);

    let title = Selector::parse("title")
        .ok()
        .and_then(|sel| document.select(&sel).next())
        .map(|el| collapse_inline_whitespace(&el.text().collect::<String>()))
        .filter(|t| !t.is_empty());

    let main_sel = Selector::parse("main").ok();
    let body_sel = Selector::parse("body").ok();

    let mut extracted = String::new();
    if let Some(main_el) = main_sel.as_ref().and_then(|s| document.select(s).next()) {
        collect_html_text(main_el, &mut extracted);
    }
    if extracted.trim().is_empty() {
        extracted.clear();
        if let Some(body_el) = body_sel.as_ref().and_then(|s| document.select(s).next()) {
            collect_html_text(body_el, &mut extracted);
        } else {
            collect_html_text(document.root_element(), &mut extracted);
        }
    }

    let cleaned = clean_extracted_lines(&extracted);
    let validated = normalize_and_validate_text(&cleaned)?;
    Ok((title, validated))
}

fn collect_html_text(el: scraper::ElementRef<'_>, out: &mut String) {
    let tag = el.value().name().to_ascii_lowercase();
    if HTML_SKIP_TAGS.contains(&tag.as_str()) {
        return;
    }
    if tag == "br" {
        out.push('\n');
        return;
    }
    let is_block = HTML_BLOCK_TAGS.contains(&tag.as_str());
    let is_cell = tag == "td" || tag == "th";
    if is_block {
        out.push('\n');
    }
    for child in el.children() {
        match child.value() {
            Node::Text(text) => out.push_str(&text.text),
            Node::Element(_) => {
                if let Some(child_el) = scraper::ElementRef::wrap(child) {
                    collect_html_text(child_el, out);
                }
            }
            _ => {}
        }
    }
    if is_block {
        out.push('\n');
    } else if is_cell {
        out.push('\t');
    }
}

fn clean_extracted_lines(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut prev_empty = true;
    for line in normalize_line_endings(raw).split('\n') {
        let collapsed = collapse_inline_whitespace(line);
        if collapsed.is_empty() {
            if !prev_empty {
                lines.push(String::new());
                prev_empty = true;
            }
        } else {
            lines.push(collapsed);
            prev_empty = false;
        }
    }
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

fn collapse_inline_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_web_bytes(bytes: &[u8], header_charset: Option<&str>, sniff_html_meta: bool) -> String {
    if let Some((enc, bom_len)) = Encoding::for_bom(bytes) {
        return enc.decode_without_bom_handling(&bytes[bom_len..]).0.into_owned();
    }
    if let Some(label) = header_charset {
        if let Some(enc) = Encoding::for_label(label.trim().as_bytes()) {
            return enc.decode_without_bom_handling(bytes).0.into_owned();
        }
    }
    if sniff_html_meta {
        if let Some(meta_charset) = sniff_meta_charset(bytes) {
            if let Some(enc) = Encoding::for_label(meta_charset.as_bytes()) {
                return enc.decode_without_bom_handling(bytes).0.into_owned();
            }
        }
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    encoding_rs::WINDOWS_1252
        .decode_without_bom_handling(bytes)
        .0
        .into_owned()
}

fn sniff_meta_charset(bytes: &[u8]) -> Option<String> {
    let head_len = bytes.len().min(8192);
    let head: String = bytes[..head_len]
        .iter()
        .map(|&b| if b.is_ascii() { b as char } else { ' ' })
        .collect();
    let lower = head.to_ascii_lowercase();

    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<meta") {
        let start = pos + rel;
        let Some(end_rel) = lower[start..].find('>') else {
            break;
        };
        let tag = &lower[start..start + end_rel + 1];
        if let Some(cs_idx) = tag.find("charset") {
            let after = tag[cs_idx + "charset".len()..].trim_start();
            if let Some(after_eq) = after.strip_prefix('=') {
                let val = after_eq.trim_start();
                let extracted = if let Some(rest) = val.strip_prefix('"') {
                    rest.split('"').next()
                } else if let Some(rest) = val.strip_prefix('\'') {
                    rest.split('\'').next()
                } else {
                    val.split(|c: char| {
                        c.is_ascii_whitespace() || c == ';' || c == '"' || c == '\'' || c == '>' || c == '/'
                    })
                    .next()
                };
                if let Some(label) = extracted.map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(label.to_string());
                }
            }
        }
        pos = start + end_rel + 1;
    }
    None
}

// --- Utilitaires internes ---

fn make_source(kind: SourceKind, title: String, origin: String, content: String) -> Source {
    Source {
        id: 0,
        project_id: 0,
        kind,
        title,
        origin,
        content,
        created_at: Utc::now().timestamp_millis(),
    }
}

fn title_from_path(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Document")
        .to_string()
}

fn check_file_size(path: &Path, max_bytes: u64) -> Result<(), String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("Impossible d'accéder au fichier : {e}"))?;
    if !meta.is_file() {
        return Err("Le chemin indiqué n'est pas un fichier.".to_string());
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "Le fichier dépasse la taille maximale autorisée de {} Mo.",
            max_bytes / (1024 * 1024)
        ));
    }
    Ok(())
}

fn read_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    check_file_size(path, max_bytes)?;
    let file = File::open(path).map_err(|e| format!("Impossible d'ouvrir le fichier : {e}"))?;
    read_bounded(
        file,
        max_bytes,
        &format!(
            "Le fichier dépasse la taille maximale autorisée de {} Mo.",
            max_bytes / (1024 * 1024)
        ),
    )
}

fn read_bounded<R: Read>(reader: R, max_bytes: u64, limit_err: &str) -> Result<Vec<u8>, String> {
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut buf = Vec::new();
    limited
        .read_to_end(&mut buf)
        .map_err(|e| format!("Erreur de lecture des données : {e}"))?;
    if buf.len() as u64 > max_bytes {
        return Err(limit_err.to_string());
    }
    Ok(buf)
}

fn normalize_line_endings(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn validate_text_length(s: &str) -> Result<(), String> {
    if s.chars().count() > MAX_TEXT_CHARS {
        return Err(format!(
            "Le texte dépasse la limite autorisée de {MAX_TEXT_CHARS} caractères."
        ));
    }
    Ok(())
}

fn normalize_and_validate_text(raw: &str) -> Result<String, String> {
    let normalized = normalize_line_endings(raw);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("Le texte de la source est vide.".to_string());
    }
    validate_text_length(trimmed)?;
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use ureq::Resolver;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "podvault_studio_sources_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn build_docx_in_memory(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = io::Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated);
            for (name, data) in files {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(data).unwrap();
            }
            zip.finish().unwrap();
        }
        cursor.into_inner()
    }

    #[test]
    fn pasted_text_and_topic_reject_empty_and_trim() {
        assert!(from_pasted_text("Titre", "   \n\t  ").is_err());
        let src = from_pasted_text("", "  Bonjour\r\nle monde  ").unwrap();
        assert_eq!(src.kind, SourceKind::Text);
        assert_eq!(src.title, "Texte collé");
        assert_eq!(src.content, "Bonjour\nle monde");

        assert!(from_topic("   ", None).is_err());
        let topic = from_topic("L'histoire de l'imprimerie", Some("Angle européen")).unwrap();
        assert_eq!(topic.kind, SourceKind::Topic);
        assert_eq!(topic.title, "L'histoire de l'imprimerie");
        assert!(topic.content.contains("Angle européen"));
    }

    #[test]
    fn decodes_utf8_utf16_and_windows_1252_encodings() {
        // UTF-8 sans BOM
        assert_eq!(decode_text_bytes("Café déjà vu".as_bytes()), "Café déjà vu");

        // UTF-8 avec BOM
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice("Épisode été".as_bytes());
        assert_eq!(decode_text_bytes(&utf8_bom), "Épisode été");

        // UTF-16 LE avec BOM
        let mut utf16_le = vec![0xFF, 0xFE];
        for unit in "Voix & café".encode_utf16() {
            utf16_le.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_text_bytes(&utf16_le), "Voix & café");

        // UTF-16 BE avec BOM
        let mut utf16_be = vec![0xFE, 0xFF];
        for unit in "Podcast à la carte".encode_utf16() {
            utf16_be.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_text_bytes(&utf16_be), "Podcast à la carte");

        // Repli Windows-1252 (0x80 = '€', 0xE9 = 'é', 0x92 = '’')
        let win1252 = b"Prix : 12 \x80 l\x92unit\xE9";
        assert_eq!(decode_text_bytes(win1252), "Prix : 12 € l’unité");
    }

    #[test]
    fn reads_txt_and_md_files_from_disk() {
        let dir = temp_dir("text_files");
        let md_path = dir.join("notes_episode.md");
        let mut data = vec![0xEF, 0xBB, 0xBF];
        data.extend_from_slice("# Introduction\r\nIdée clé.".as_bytes());
        std::fs::write(&md_path, &data).unwrap();

        let src = from_file(&md_path).unwrap();
        assert_eq!(src.kind, SourceKind::TextFile);
        assert_eq!(src.title, "notes_episode");
        assert_eq!(src.content, "# Introduction\nIdée clé.");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extracts_docx_paragraphs_tabs_linebreaks_tables_and_entities_only_from_document_xml() {
        let document_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p>
      <w:r><w:t>Bonjour &amp; bienvenue &lt;ici&gt; &quot;l&#x2019;&#233;quipe&quot;!</w:t></w:r>
      <w:del><w:r><w:t>TEXTE SUPPRIME</w:t></w:r></w:del>
    </w:p>
    <w:p>
      <w:r><w:t>ColA</w:t><w:tab/><w:t>ColB</w:t><w:br/><w:t>Ligne 2</w:t></w:r>
    </w:p>
    <w:tbl>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Nom</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>Valeur</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>Durée</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>15 min</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
  </w:body>
</w:document>"#;

        let header_xml = br#"<w:hdr><w:p><w:r><w:t>IGNORE_HEADER</w:t></w:r></w:p></w:hdr>"#;

        let docx_bytes = build_docx_in_memory(&[
            ("word/header1.xml", header_xml),
            ("word/document.xml", document_xml.as_bytes()),
        ]);

        let text = extract_docx_text_from_bytes(&docx_bytes).unwrap();
        assert!(text.contains("Bonjour & bienvenue <ici> \"l’équipe\"!"));
        assert!(text.contains("ColA\tColB\nLigne 2"));
        assert!(text.contains("Nom\tValeur"));
        assert!(text.contains("Durée\t15 min"));
        assert!(!text.contains("IGNORE_HEADER"));
        assert!(!text.contains("TEXTE SUPPRIME"));
    }

    #[test]
    fn rejects_docx_zip_bomb_during_decompression() {
        // Construit une archive DOCX très compressée dépassant MAX_DOCX_XML_BYTES une fois décompressée
        let payload_len = (MAX_DOCX_XML_BYTES as usize) + 512 * 1024;
        let mut huge_xml = Vec::with_capacity(payload_len + 128);
        huge_xml.extend_from_slice(b"<w:document><w:body><w:p><w:r><w:t>");
        huge_xml.resize(payload_len, b'a');
        huge_xml.extend_from_slice(b"</w:t></w:r></w:p></w:body></w:document>");

        let zip_bytes = build_docx_in_memory(&[("word/document.xml", &huge_xml)]);
        // Vérifie que la bombe compressée est minuscule sur disque/mémoire mais bloquée
        assert!(zip_bytes.len() < 256 * 1024);

        let err = extract_docx_text_from_bytes(&zip_bytes).unwrap_err();
        assert!(err.contains("limite") || err.contains("décompressée"));

        // Teste aussi le garde-fou en streaming avec une borne réduite indépendante de l'en-tête
        let small_docx = build_docx_in_memory(&[(
            "word/document.xml",
            b"<w:document><w:body><w:p><w:r><w:t>0123456789abcdef</w:t></w:r></w:p></w:body></w:document>",
        )]);
        assert!(extract_docx_text_with_limit(io::Cursor::new(&small_docx), 32).is_err());
    }

    fn build_minimal_pdf(content_stream: &[u8], with_font: bool) -> Vec<u8> {
        let mut pdf = Vec::new();
        let mut offsets: Vec<usize> = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");

        let push_obj = |buf: &mut Vec<u8>, offs: &mut Vec<usize>, body: &[u8]| {
            offs.push(buf.len());
            buf.extend_from_slice(body);
        };

        push_obj(
            &mut pdf,
            &mut offsets,
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        );
        push_obj(
            &mut pdf,
            &mut offsets,
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
        );
        if with_font {
            push_obj(
                &mut pdf,
                &mut offsets,
                b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>\nendobj\n",
            );
        } else {
            push_obj(
                &mut pdf,
                &mut offsets,
                b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 4 0 R >>\nendobj\n",
            );
        }

        let mut obj4 = format!("4 0 obj\n<< /Length {} >>\nstream\n", content_stream.len())
            .into_bytes();
        obj4.extend_from_slice(content_stream);
        obj4.extend_from_slice(b"\nendstream\nendobj\n");
        push_obj(&mut pdf, &mut offsets, &obj4);

        if with_font {
            push_obj(
                &mut pdf,
                &mut offsets,
                b"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
            );
        }

        let xref_offset = pdf.len();
        let count = offsets.len() + 1;
        pdf.extend_from_slice(format!("xref\n0 {count}\n0000000000 65535 f \n").as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n")
                .as_bytes(),
        );
        pdf
    }

    #[test]
    fn handles_malformed_pdf_without_panicking_and_rejects_scanned_pdf() {
        // PDF complètement corrompu ou tronqué -> erreur propre sans panic
        assert!(extract_pdf_text_from_bytes(b"%PDF-1.7\n\x00\xFFgarbage<<>>xref\ntrailer").is_err());
        assert!(extract_pdf_text_from_bytes(b"pas du tout un pdf").is_err());
        assert!(extract_pdf_text_from_bytes(b"").is_err());

        // PDF valide avec texte extractible
        let text_pdf = build_minimal_pdf(b"BT /F1 12 Tf 20 100 Td (Bonjour PodVault) Tj ET", true);
        let extracted = extract_pdf_text_from_bytes(&text_pdf).unwrap();
        assert!(extracted.contains("Bonjour PodVault"));

        // PDF valide sans aucun texte (ex. document scanné sans couche texte)
        let empty_text_pdf = build_minimal_pdf(b"", false);
        let err = extract_pdf_text_from_bytes(&empty_text_pdf).unwrap_err();
        assert!(
            err.to_lowercase().contains("scann") || err.to_lowercase().contains("aucun texte"),
            "Message inattendu pour PDF sans texte : {err}"
        );
    }

    #[test]
    fn extracts_html_title_and_main_content_ignoring_chrome_and_respecting_charset() {
        let html = r#"<!DOCTYPE html>
<html>
<head>
  <title>  Histoire de la radio  </title>
  <style>body { color: red; }</style>
  <script>console.log("SECRET_JS");</script>
</head>
<body>
  <header><h1>Logo du site</h1></header>
  <nav><a href="/">Accueil</a><a href="/a-propos">À propos</a></nav>
  <main>
    <article>
      <h1>Les débuts de la FM</h1>
      <p>Premier paragraphe utile.</p>
      <p>Second paragraphe avec <strong>emphase</strong>.</p>
      <aside>Publicité latérale à ignorer</aside>
    </article>
  </main>
  <footer>Mentions légales</footer>
</body>
</html>"#;

        let (title, text) = extract_html_content(html.as_bytes(), Some("utf-8")).unwrap();
        assert_eq!(title.as_deref(), Some("Histoire de la radio"));
        assert!(text.contains("Les débuts de la FM"));
        assert!(text.contains("Premier paragraphe utile."));
        assert!(text.contains("Second paragraphe avec emphase."));
        assert!(!text.contains("SECRET_JS"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("Logo du site"));
        assert!(!text.contains("Accueil"));
        assert!(!text.contains("Publicité latérale"));
        assert!(!text.contains("Mentions légales"));

        // Respect du charset déclaré dans l'en-tête HTTP (Windows-1252)
        let win1252_html = b"<html><head><title>Caf\xE9</title></head><body><p>10 \x80 d\x92\xE9conomie</p></body></html>";
        let (t2, body2) = extract_html_content(win1252_html, Some("windows-1252")).unwrap();
        assert_eq!(t2.as_deref(), Some("Café"));
        assert_eq!(body2, "10 € d’économie");

        // Respect du charset déclaré dans <meta charset="iso-8859-1">
        let meta_html = b"<html><head><meta charset=\"iso-8859-1\"><title>\xC9t\xE9</title></head><body><p>D\xE9j\xE0 pr\xEAt</p></body></html>";
        let (t3, body3) = extract_html_content(meta_html, None).unwrap();
        assert_eq!(t3.as_deref(), Some("Été"));
        assert_eq!(body3, "Déjà prêt");
    }

    #[test]
    fn rejects_private_local_ipv4_and_ipv6_addresses_and_allows_public() {
        let forbidden = [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "10.255.255.254",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.255.254",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.10",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "64:ff9b::10.0.0.1",
        ];
        for ip_str in forbidden {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(is_forbidden_ip(ip), "IP privée/locale devrait être refusée : {ip_str}");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "2606:2800:220:1:248:1893:25c8:1946",
            "::ffff:93.184.216.34",
        ];
        for ip_str in allowed {
            let ip: IpAddr = ip_str.parse().unwrap();
            assert!(!is_forbidden_ip(ip), "IP publique devrait être autorisée : {ip_str}");
        }

        // Validation d'URL directe
        assert!(validate_web_url("http://127.0.0.1/").is_err());
        assert!(validate_web_url("http://[::1]/").is_err());
        assert!(validate_web_url("http://[::ffff:192.168.1.1]/").is_err());
        assert!(validate_web_url("http://localhost:8080/").is_err());
        assert!(validate_web_url("http://sub.localhost/").is_err());
        assert!(validate_web_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_web_url("ftp://example.com/file.txt").is_err());
        assert!(validate_web_url("https://example.com/article").is_ok());
    }

    #[derive(Debug, Clone)]
    struct MockDns {
        records: HashMap<String, Vec<SocketAddr>>,
    }

    impl DnsLookup for MockDns {
        fn lookup(&self, netloc: &str) -> io::Result<Vec<SocketAddr>> {
            self.records
                .get(netloc)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "domaine inconnu"))
        }
    }

    #[test]
    fn safe_resolver_blocks_private_dns_and_integrates_with_ureq() {
        let mut records = HashMap::new();
        records.insert(
            "rebind.example:80".to_string(),
            vec!["127.0.0.1:80".parse().unwrap()],
        );
        records.insert(
            "mixed.example:80".to_string(),
            vec![
                "93.184.216.34:80".parse().unwrap(),
                "10.0.0.5:80".parse().unwrap(),
            ],
        );
        records.insert(
            "ipv6priv.example:80".to_string(),
            vec!["[fd00::1]:80".parse().unwrap()],
        );
        records.insert(
            "public.example:80".to_string(),
            vec!["93.184.216.34:80".parse().unwrap()],
        );

        let resolver = SafeResolver::with_lookup(MockDns { records });
        assert!(resolver.resolve("rebind.example:80").is_err());
        assert!(resolver.resolve("mixed.example:80").is_err());
        assert!(resolver.resolve("ipv6priv.example:80").is_err());
        assert_eq!(resolver.resolve("public.example:80").unwrap().len(), 1);

        // Vérifie que ureq appelle bien SafeResolver et rejette sans connexion réseau
        let fetcher = UreqFetcher::new(resolver);
        let err = fetch_web_source("http://rebind.example/test", &fetcher).unwrap_err();
        assert_eq!(err, FORBIDDEN_IP_MESSAGE);
    }

    struct MockHttpFetcher {
        responses: HashMap<String, (u16, Option<String>, Option<String>, Vec<u8>)>,
        resolver: SafeResolver<MockDns>,
    }

    impl HttpFetcher for MockHttpFetcher {
        fn get_once(&self, url: &Url) -> Result<HttpResponseData, String> {
            // Rejoue exactement la résolution DNS sécurisée sur chaque hôte (y compris redirections)
            if let Some(host) = url.host_str() {
                let port = url.port_or_known_default().unwrap_or(80);
                let netloc = format!("{host}:{port}");
                if url.host().map(|h| matches!(h, Host::Domain(_))).unwrap_or(false) {
                    self.resolver
                        .resolve(&netloc)
                        .map_err(|e| e.to_string())?;
                }
            }
            let (status, location, content_type, body) = self
                .responses
                .get(url.as_str())
                .cloned()
                .ok_or_else(|| format!("URL absente du mock : {url}"))?;
            Ok(HttpResponseData {
                status,
                location,
                content_type,
                body,
            })
        }
    }

    #[test]
    fn rejects_redirects_to_private_addresses_and_enforces_web_limits() {
        let mut dns_records = HashMap::new();
        dns_records.insert(
            "public.example:443".to_string(),
            vec!["93.184.216.34:443".parse().unwrap()],
        );
        dns_records.insert(
            "internal.example:80".to_string(),
            vec!["10.0.0.42:80".parse().unwrap()],
        );

        let mut responses = HashMap::new();
        // Redirection vers IPv4 loopback littérale
        responses.insert(
            "https://public.example/to-loopback".to_string(),
            (302, Some("http://127.0.0.1/secret".to_string()), None, Vec::new()),
        );
        // Redirection vers IPv4 mappée en IPv6 privée
        responses.insert(
            "https://public.example/to-v6mapped".to_string(),
            (
                302,
                Some("http://[::ffff:192.168.1.1]/admin".to_string()),
                None,
                Vec::new(),
            ),
        );
        // Redirection vers un domaine qui résout en IP privée RFC 1918
        responses.insert(
            "https://public.example/to-dns-private".to_string(),
            (
                301,
                Some("http://internal.example/data".to_string()),
                None,
                Vec::new(),
            ),
        );
        // Redirection vers un protocole non HTTP
        responses.insert(
            "https://public.example/to-file".to_string(),
            (302, Some("file:///C:/Windows/win.ini".to_string()), None, Vec::new()),
        );
        // Chaîne de 6 redirections (> MAX_WEB_REDIRECTS = 5)
        for i in 0..=5 {
            responses.insert(
                format!("https://public.example/hop-{i}"),
                (
                    302,
                    Some(format!("https://public.example/hop-{}", i + 1)),
                    None,
                    Vec::new(),
                ),
            );
        }
        // Type MIME binaire refusé
        responses.insert(
            "https://public.example/image".to_string(),
            (200, None, Some("image/png".to_string()), vec![1, 2, 3]),
        );
        // Corps > 10 Mo refusé
        responses.insert(
            "https://public.example/huge".to_string(),
            (
                200,
                None,
                Some("text/plain; charset=utf-8".to_string()),
                vec![b'x'; MAX_WEB_BODY_BYTES + 1],
            ),
        );
        // Redirection légitime vers une page HTML publique
        responses.insert(
            "https://public.example/ok-redirect".to_string(),
            (302, Some("/article".to_string()), None, Vec::new()),
        );
        responses.insert(
            "https://public.example/article".to_string(),
            (
                200,
                None,
                Some("text/html; charset=utf-8".to_string()),
                b"<html><head><title>Article</title></head><body><nav>Menu</nav><main><p>Contenu principal.</p></main></body></html>".to_vec(),
            ),
        );

        let fetcher = MockHttpFetcher {
            responses,
            resolver: SafeResolver::with_lookup(MockDns {
                records: dns_records,
            }),
        };

        assert_eq!(
            fetch_web_source("https://public.example/to-loopback", &fetcher).unwrap_err(),
            FORBIDDEN_IP_MESSAGE
        );
        assert_eq!(
            fetch_web_source("https://public.example/to-v6mapped", &fetcher).unwrap_err(),
            FORBIDDEN_IP_MESSAGE
        );
        assert_eq!(
            fetch_web_source("https://public.example/to-dns-private", &fetcher).unwrap_err(),
            FORBIDDEN_IP_MESSAGE
        );
        assert!(fetch_web_source("https://public.example/to-file", &fetcher).is_err());
        assert!(fetch_web_source("https://public.example/hop-0", &fetcher)
            .unwrap_err()
            .contains("redirections"));
        assert!(fetch_web_source("https://public.example/image", &fetcher).is_err());
        assert!(fetch_web_source("https://public.example/huge", &fetcher)
            .unwrap_err()
            .contains("10 Mo"));

        let src = fetch_web_source("https://public.example/ok-redirect", &fetcher).unwrap();
        assert_eq!(src.kind, SourceKind::Web);
        assert_eq!(src.title, "Article");
        assert_eq!(src.origin, "https://public.example/article");
        assert_eq!(src.content, "Contenu principal.");
    }
}
