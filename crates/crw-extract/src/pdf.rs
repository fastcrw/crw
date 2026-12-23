//! PDF → markdown adapter over the pure-Rust [`pdf_inspector`] crate.
//!
//! This is the single quarantine point for the `pdf-inspector` v0.1.0 API.
//! Everything the rest of the workspace needs flows through [`convert`] and
//! the [`PdfExtract`] / [`PdfError`] types, so an upstream API change touches
//! only this file.
//!
//! Behaviour:
//! - Classifies the document first (cheap, ~10–50ms) to flag scanned /
//!   image-only PDFs — `pdf-inspector` has NO OCR, so those yield empty or
//!   partial text plus a warning rather than an error.
//! - Runs the full detect→extract→markdown pipeline ([`process_pdf_mem`]).
//! - Backfills the document title from the PDF `/Info` dictionary.
//! - Wraps the (lopdf-backed) parse in [`catch_unwind`] — malformed PDFs can
//!   panic inside lopdf, and a panic must not take down a worker thread.
//!
//! When the `pdf` cargo feature is disabled the whole pipeline compiles to a
//! stub returning [`PdfError::Disabled`], so call sites build unconditionally.

#[cfg(feature = "pdf")]
use std::borrow::Cow;
use std::fmt;

use serde::{Deserialize, Serialize};

/// `true` when this crate was compiled with the `pdf` feature (PDF conversion
/// available). Surfaced via `/v2/capabilities` so SaaS frontends can gate the
/// upload UI on real support rather than assuming it.
pub const PDF_SUPPORTED: bool = cfg!(feature = "pdf");

/// Structured result of a PDF → markdown conversion. Serializable so it can
/// cross the sandbox subprocess boundary (worker → parent over a pipe).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PdfExtract {
    /// Concatenated markdown for the whole document.
    pub markdown: String,
    /// Plain-text rendition (markdown formatting stripped).
    pub plain_text: String,
    /// Number of pages in the document.
    pub page_count: usize,
    /// Title from the PDF metadata, if present.
    pub title: Option<String>,
    /// `true` when the document is scanned / image-only (no usable text layer).
    pub is_scanned: bool,
    /// Human-readable warnings (scanned, encoding issues, truncation, …).
    pub warnings: Vec<String>,
    /// MIME type of an office document converted by [`convert`]; `None` for a
    /// PDF. Defaulted so an older sandbox worker's JSON still deserializes.
    #[serde(default)]
    pub content_type: Option<String>,
}

/// MIME types a conversion reports for the office formats it reads. Plain
/// data (no parser types), so it exists with the `pdf` feature off too.
pub const DOCUMENT_MIMES: &[&str] = &[
    "application/msword",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.oasis.opendocument.text",
    "application/vnd.ms-powerpoint",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/rtf",
    "application/epub+zip",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.oasis.opendocument.spreadsheet",
    "application/vnd.oasis.opendocument.presentation",
    "application/vnd.ms-excel",
];

/// Internal content type the HTTP tier stamps on a fetched body whose opening
/// bytes say it may be an office document ([`is_office_candidate`]). It only
/// routes the body to [`convert`]: a successful conversion replaces it with
/// the real MIME type, and a failed one is an error, so it never reaches a
/// caller.
pub const OFFICE_CANDIDATE: &str = "application/x-crw-office-candidate";

/// True for a FETCHED body the document parser takes: a PDF, or an office
/// candidate the HTTP tier recognized by its bytes. The fetch ladder and the
/// scrape and crawl paths gate their document branch on this instead of on
/// PDF alone. A declared office type alone does not count: a challenge page
/// served under a .docx type is still a page that may need a browser.
pub fn is_document_content_type(ct: Option<&str>) -> bool {
    ct.is_some_and(|ct| ct == "application/pdf" || ct == OFFICE_CANDIDATE)
}

/// Cheap signature check, safe on any thread: the body opens like a ZIP
/// package, an OLE compound file or RTF, the containers every office format
/// uses. It decompresses nothing. The real format detection reads parts of
/// the package, so it runs inside [`convert`], under the parse limits.
/// Always false with the `pdf` feature off, so nothing is routed to a parser
/// that is not there.
pub fn is_office_candidate(bytes: &[u8]) -> bool {
    const OLE_MAGIC: &[u8] = &[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
    cfg!(feature = "pdf")
        && (bytes.starts_with(b"PK\x03\x04")
            || bytes.starts_with(OLE_MAGIC)
            || bytes.starts_with(b"{\\rtf"))
}

/// The canonical MIME type for a format anydoc detected from the file itself
/// (never from a declared type or file name). `None` for PDF and CSV, which
/// never reach the office branch.
#[cfg(feature = "pdf")]
fn document_mime(bytes: &[u8], format: anydoc::Format) -> Option<&'static str> {
    use anydoc::Format;
    Some(match format {
        Format::Doc => DOCUMENT_MIMES[0],
        Format::Docx => DOCUMENT_MIMES[1],
        Format::Odt => DOCUMENT_MIMES[2],
        Format::Ppt => DOCUMENT_MIMES[3],
        Format::Pptx => DOCUMENT_MIMES[4],
        Format::Rtf => DOCUMENT_MIMES[5],
        Format::Epub => DOCUMENT_MIMES[6],
        // anydoc names one format for every workbook; the container tells
        // a legacy OLE .xls from a ZIP .xlsx.
        Format::Excel if bytes.starts_with(b"PK") => DOCUMENT_MIMES[7],
        Format::Excel => DOCUMENT_MIMES[10],
        Format::Ods => DOCUMENT_MIMES[8],
        Format::Odp => DOCUMENT_MIMES[9],
        _ => return None,
    })
}

/// Failure modes for PDF conversion. Insulates the rest of the codebase from
/// the upstream `pdf_inspector::PdfError` so warning/HTTP-status mapping has a
/// stable surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfError {
    /// Password-protected / encrypted PDF (not supported — no key handling).
    Encrypted,
    /// Bytes are not a PDF (bad magic / header).
    NotAPdf,
    /// Structurally broken or unparseable PDF (also covers caught panics).
    Corrupt(String),
    /// PDF support was compiled out (`--no-default-features`).
    Disabled,
    /// Parse exceeded the configured wall-clock budget.
    Timeout,
    /// A FlateDecode stream decompresses beyond the configured byte cap
    /// (decompression-bomb guard) — rejected before the full payload is
    /// allocated.
    TooLarge,
}

impl PdfError {
    /// Stable, machine-friendly error code for API responses / warnings.
    pub fn code(&self) -> &'static str {
        match self {
            PdfError::Encrypted => "pdf_encrypted",
            PdfError::NotAPdf => "pdf_not_a_pdf",
            PdfError::Corrupt(_) => "pdf_parse_failed",
            PdfError::Disabled => "pdf_disabled",
            PdfError::Timeout => "pdf_timeout",
            PdfError::TooLarge => "pdf_too_large",
        }
    }

    /// Reconstruct an error from its [`code`](Self::code) — used to carry the
    /// failure back across the sandbox subprocess boundary.
    pub fn from_code(code: &str) -> PdfError {
        match code {
            "pdf_encrypted" => PdfError::Encrypted,
            "pdf_not_a_pdf" => PdfError::NotAPdf,
            "pdf_disabled" => PdfError::Disabled,
            "pdf_timeout" => PdfError::Timeout,
            "pdf_too_large" => PdfError::TooLarge,
            _ => PdfError::Corrupt("sandbox worker reported failure".to_string()),
        }
    }
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdfError::Encrypted => {
                write!(
                    f,
                    "pdf_encrypted: password-protected PDFs are not supported"
                )
            }
            PdfError::NotAPdf => write!(f, "pdf_not_a_pdf: bytes are not a valid PDF"),
            PdfError::Corrupt(detail) => write!(f, "pdf_parse_failed: {detail}"),
            PdfError::Disabled => write!(f, "pdf_disabled: PDF support not compiled in"),
            PdfError::Timeout => write!(f, "pdf_timeout: parse exceeded the time budget"),
            PdfError::TooLarge => write!(
                f,
                "pdf_too_large: document decompresses beyond the allowed size \
                 (possible decompression bomb)"
            ),
        }
    }
}

impl std::error::Error for PdfError {}

/// Convert raw PDF bytes into markdown (and, when `want_plaintext`, a
/// plain-text rendition).
///
/// This is pure-CPU and synchronous (lopdf + rayon under the hood) — callers
/// that run inside an async runtime MUST wrap it in `spawn_blocking`.
#[cfg(feature = "pdf")]
pub fn convert(
    bytes: &[u8],
    want_plaintext: bool,
    max_pages: Option<usize>,
    max_decompressed_bytes: usize,
) -> Result<PdfExtract, PdfError> {
    use pdf_inspector::{PdfError as UpstreamError, PdfOptions, PdfType};

    // Office documents go to anydoc. A PDF never opens like a ZIP, OLE file
    // or RTF, so it never takes this branch. A container that is not an office
    // document (a plain ZIP) reports `NotAPdf`, as it did before.
    if is_office_candidate(bytes) {
        return convert_office(bytes, want_plaintext);
    }

    // Decompression-bomb guard FIRST: reject a file whose FlateDecode streams
    // inflate beyond the cap before pdf-inspector allocates the full payload.
    // Runs in bounded memory (a fixed read buffer), so a 5 MB → 5 GB bomb is
    // refused having allocated only kilobytes. `0` disables the guard.
    let checked = match max_decompressed_bytes {
        0 => Cow::Borrowed(bytes),
        cap => check_decompression_bomb(bytes, cap)?,
    };
    let bytes = checked.as_ref();

    // Map upstream errors → our stable surface.
    fn map_err(e: UpstreamError) -> PdfError {
        match e {
            UpstreamError::Encrypted => PdfError::Encrypted,
            UpstreamError::NotAPdf(_) => PdfError::NotAPdf,
            UpstreamError::InvalidStructure => {
                PdfError::Corrupt("invalid PDF structure".to_string())
            }
            UpstreamError::Parse(msg) => PdfError::Corrupt(msg),
            UpstreamError::Io(e) => PdfError::Corrupt(format!("io error: {e}")),
        }
    }

    // lopdf can panic on adversarial input; isolate it so a bad PDF can't
    // unwind across the FFI/worker boundary. AssertUnwindSafe is sound here:
    // we only read `bytes` and return owned data — no shared mutable state
    // is left in an inconsistent state by a panic.
    let run = || -> Result<PdfExtract, PdfError> {
        // 1. Cheap classification for routing / scanned detection.
        let classification = pdf_inspector::classify_pdf_mem(bytes).map_err(map_err)?;
        let is_scanned = matches!(
            classification.pdf_type,
            PdfType::Scanned | PdfType::ImageBased
        );

        let mut warnings = Vec::new();
        if is_scanned {
            warnings.push(
                "pdf_scanned: document has no embedded text layer; OCR is not supported, \
                 extracted text may be empty or partial"
                    .to_string(),
            );
        }

        // 2. Full detect → extract → markdown pipeline (optionally page-capped).
        let result = match max_pages {
            Some(n) if n > 0 => {
                let opts = PdfOptions::new().pages(1..=(n as u32));
                pdf_inspector::process_pdf_mem_with_options(bytes, opts).map_err(map_err)?
            }
            _ => pdf_inspector::process_pdf_mem(bytes).map_err(map_err)?,
        };

        if result.has_encoding_issues {
            warnings.push(
                "pdf_encoding_issues: broken font encodings detected; some text may be garbled"
                    .to_string(),
            );
        }
        if !result.pages_needing_ocr.is_empty() && !is_scanned {
            warnings.push(format!(
                "pdf_partial_text: {} page(s) need OCR and were not fully extracted",
                result.pages_needing_ocr.len()
            ));
        }

        let markdown = result.markdown.unwrap_or_default();
        let plain_text = if want_plaintext {
            markdown_to_plain_text(&markdown)
        } else {
            String::new()
        };

        Ok(PdfExtract {
            markdown,
            plain_text,
            page_count: result.page_count as usize,
            title: result.title.filter(|t| !t.trim().is_empty()),
            is_scanned,
            warnings,
            content_type: None,
        })
    };

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(res) => res,
        Err(_) => Err(PdfError::Corrupt("panic while parsing PDF".to_string())),
    }
}

/// Office document to markdown through anydoc. Its own fixed limits stop
/// decompression bombs and pathological nesting (`ResourceLimit`); the caller's
/// parse semaphore, timeout and optional sandbox apply exactly as for PDFs. A
/// document has no pages, so it counts as one (one credit per file).
#[cfg(feature = "pdf")]
fn convert_office(bytes: &[u8], want_plaintext: bool) -> Result<PdfExtract, PdfError> {
    use anydoc::ConvertError;

    // Detected once, so the reported type and the parser that ran agree.
    let run = || {
        let unsupported = || ConvertError::Unsupported(String::new());
        let format = anydoc::Format::from_bytes(bytes).ok_or_else(unsupported)?;
        let mime = document_mime(bytes, format).ok_or_else(unsupported)?;
        anydoc::to_markdown_bytes(bytes, format).map(|md| (mime, md))
    };
    let (mime, markdown) = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(Ok(done)) => done,
        Ok(Err(ConvertError::Unsupported(_))) => return Err(PdfError::NotAPdf),
        Ok(Err(ConvertError::Encrypted)) => return Err(PdfError::Encrypted),
        Ok(Err(ConvertError::ResourceLimit { .. })) => return Err(PdfError::TooLarge),
        Ok(Err(e)) => return Err(PdfError::Corrupt(e.to_string())),
        Err(_) => {
            return Err(PdfError::Corrupt(
                "panic while parsing document".to_string(),
            ));
        }
    };
    let title = markdown
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let plain_text = if want_plaintext {
        markdown_to_plain_text(&markdown)
    } else {
        String::new()
    };
    let mut warnings = Vec::new();
    if markdown.trim().is_empty() {
        warnings.push(
            "document_empty: the file has no extractable text (images only, or empty)".to_string(),
        );
    }
    Ok(PdfExtract {
        markdown,
        plain_text,
        page_count: 1,
        title,
        is_scanned: false,
        warnings,
        content_type: Some(mime.to_string()),
    })
}

/// Decompression-bomb guard: returns the bytes to parse, or refuses the file.
///
/// A photo-heavy manual holds hundreds of MB of raw pixels that text extraction
/// has no use for. So a file over the cap gets a second chance with the data of
/// its pictures zeroed in a copy, and that copy is checked like any other file.
/// The parser therefore only ever sees bytes that passed [`inflates_within`]: a
/// `/Subtype /Image` tag on a stream that a page or a font also names buys
/// nothing.
///
/// Conservative: if the structure can't be parsed we don't treat that as a bomb;
/// the main parser will surface the proper corrupt/encrypted error.
#[cfg(feature = "pdf")]
fn check_decompression_bomb(bytes: &[u8], cap: usize) -> Result<Cow<'_, [u8]>, PdfError> {
    use lopdf::Document;

    let Ok(doc) = Document::load_mem(bytes) else {
        return Ok(Cow::Borrowed(bytes));
    };
    if inflates_within(&doc, cap) {
        return Ok(Cow::Borrowed(bytes));
    }
    let blanked = without_pictures(&doc, bytes);
    drop(doc);
    match Document::load_mem(&blanked) {
        Ok(doc) if inflates_within(&doc, cap) => Ok(Cow::Owned(blanked)),
        _ => Err(PdfError::TooLarge),
    }
}

/// Bounded-inflates each FlateDecode stream, stopping the moment the running
/// total would exceed `cap`. Peak memory is the 16 KiB read buffer, so a
/// malicious file never gets to allocate its multi-GB payload. Non-Flate streams
/// are skipped (bounded by file size), and so is what is not valid zlib.
#[cfg(feature = "pdf")]
fn inflates_within(doc: &lopdf::Document, cap: usize) -> bool {
    use std::io::Read;

    let mut budget = cap;
    let mut buf = [0u8; 16 * 1024];
    for stream in doc.objects.values().filter_map(|o| o.as_stream().ok()) {
        if !is_flate(stream) {
            continue;
        }
        let mut dec = flate2::read::ZlibDecoder::new(stream.content.as_slice());
        while let Ok(n @ 1..) = dec.read(&mut buf) {
            if n > budget {
                return false;
            }
            budget -= n;
        }
    }
    true
}

#[cfg(feature = "pdf")]
fn is_flate(stream: &lopdf::Stream) -> bool {
    use lopdf::Object;

    match stream.dict.get(b"Filter") {
        Ok(Object::Name(n)) => n.as_slice() == b"FlateDecode",
        Ok(Object::Array(arr)) => arr
            .iter()
            .any(|f| matches!(f, Object::Name(n) if n.as_slice() == b"FlateDecode")),
        _ => false,
    }
}

/// A copy of the file with the data of its Flate pictures zeroed in place, so no
/// offset moves. Data that is not where the cross-reference table says (an
/// encrypted file, say) is left alone.
#[cfg(feature = "pdf")]
fn without_pictures(doc: &lopdf::Document, bytes: &[u8]) -> Vec<u8> {
    use lopdf::xref::XrefEntry;

    let mut out = bytes.to_vec();
    for (id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else {
            continue;
        };
        let subtype = stream.dict.get(b"Subtype").and_then(|o| o.as_name());
        if !matches!(subtype, Ok(b"Image")) || !is_flate(stream) {
            continue;
        }
        let Some(XrefEntry::Normal { offset, .. }) = doc.reference_table.get(id.0) else {
            continue;
        };
        let data = stream.content.as_slice();
        let range = stream_data_start(bytes, *offset as usize)
            .and_then(|start| Some(start..start.checked_add(data.len())?))
            .filter(|r| bytes.get(r.clone()) == Some(data));
        if let Some(range) = range {
            out[range].fill(0);
        }
    }
    out
}

/// Where the data of the stream object at `offset` starts: after the first
/// `stream` keyword and its line end. A dictionary is far shorter than the
/// 64 KiB searched.
#[cfg(feature = "pdf")]
fn stream_data_start(bytes: &[u8], offset: usize) -> Option<usize> {
    let object = bytes.get(offset..)?;
    let window = &object[..object.len().min(64 * 1024)];
    let after = window.windows(6).position(|w| w == b"stream")? + 6;
    let line_end = match object.get(after..)? {
        [b'\r', b'\n', ..] => 2,
        [b'\r' | b'\n', ..] => 1,
        _ => return None,
    };
    Some(offset + after + line_end)
}

/// Stub used when the `pdf` feature is disabled — keeps call sites compiling.
#[cfg(not(feature = "pdf"))]
pub fn convert(
    _bytes: &[u8],
    _want_plaintext: bool,
    _max_pages: Option<usize>,
    _max_decompressed_bytes: usize,
) -> Result<PdfExtract, PdfError> {
    Err(PdfError::Disabled)
}

/// Best-effort markdown → plain-text: strips the lightweight markdown markers
/// `pdf-inspector` emits (ATX headings, bold/italic, list bullets, link
/// syntax) so the `plainText` format is genuinely plain. Intentionally simple
/// — PDF markdown is mostly prose, not a full CommonMark document.
#[cfg(feature = "pdf")]
fn markdown_to_plain_text(md: &str) -> String {
    use once_cell::sync::Lazy;
    use regex::Regex;

    static LINK: Lazy<Regex> = Lazy::new(|| Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
    static EMPH: Lazy<Regex> = Lazy::new(|| Regex::new(r"(\*\*|\*|__|_|`)").unwrap());

    let mut out = String::with_capacity(md.len());
    for line in md.lines() {
        let mut l = line.trim_end();
        // Drop leading ATX heading markers ("## ").
        l = l.trim_start_matches('#').trim_start();
        // Drop common list bullets.
        if let Some(rest) = l
            .strip_prefix("- ")
            .or_else(|| l.strip_prefix("* "))
            .or_else(|| l.strip_prefix("+ "))
        {
            l = rest;
        }
        let l = LINK.replace_all(l, "$1");
        let l = EMPH.replace_all(&l, "");
        out.push_str(l.trim_end());
        out.push('\n');
    }
    out.trim().to_string()
}

#[cfg(all(test, feature = "pdf"))]
mod tests {
    use super::*;

    #[test]
    fn markdown_strip_produces_plain_text() {
        let md = "# Title\n\nSome **bold** and *italic* and `code`.\n- item one\n[link](http://x)";
        let txt = markdown_to_plain_text(md);
        assert!(txt.contains("Title"));
        assert!(txt.contains("Some bold and italic and code."));
        assert!(txt.contains("item one"));
        assert!(txt.contains("link"));
        assert!(!txt.contains('*'));
        assert!(!txt.contains('#'));
        assert!(!txt.contains('['));
    }

    #[test]
    fn corrupt_bytes_do_not_panic() {
        let res = convert(b"%PDF-1.4 not really a pdf", false, None, 0);
        assert!(res.is_err(), "garbage should error, not panic");
    }

    #[test]
    fn non_pdf_bytes_error() {
        let res = convert(b"<html>hi</html>", false, None, 0);
        assert!(matches!(
            res,
            Err(PdfError::NotAPdf) | Err(PdfError::Corrupt(_))
        ));
    }

    /// `len` zero bytes as a FlateDecode stream object, a few KB on the wire.
    fn flate_zeros(dict: &str, len: usize) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&vec![0u8; len]).unwrap();
        let comp = enc.finish().unwrap();
        let mut s = format!(
            "<< {dict} /Length {} /Filter /FlateDecode >>\nstream\n",
            comp.len()
        )
        .into_bytes();
        s.extend_from_slice(&comp);
        s.extend_from_slice(b"\nendstream");
        s
    }

    /// A one-page PDF: `page` goes into the page dictionary, `objs` are the
    /// objects from number 4 on.
    fn one_page_pdf(page: &str, objs: Vec<Vec<u8>>) -> Vec<u8> {
        let mut all = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] {page} >>").into_bytes(),
        ];
        all.extend(objs);

        let mut pdf = b"%PDF-1.5\n".to_vec();
        let mut offs = Vec::new();
        for (i, body) in all.iter().enumerate() {
            offs.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        let size = all.len() + 1;
        pdf.extend_from_slice(format!("xref\n0 {size}\n0000000000 65535 f \n").as_bytes());
        for o in &offs {
            pdf.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );
        pdf
    }

    const MB: usize = 1024 * 1024;
    const IMAGE: &str = "/Type /XObject /Subtype /Image /Width 8192 /Height 8192";

    #[test]
    fn decompression_bomb_rejected_before_alloc() {
        // A content stream that inflates to 64 MB of zeros from a few hundred
        // KB. With a 1 MB cap it must be refused with TooLarge (and the guard
        // never allocates the 64 MB).
        let pdf = one_page_pdf("/Contents 4 0 R", vec![flate_zeros("", 64 * MB)]);

        let res = convert(&pdf, false, None, MB);
        assert!(
            matches!(res, Err(PdfError::TooLarge)),
            "bomb should be rejected with TooLarge, got {res:?}"
        );

        // With the guard disabled (cap 0) the same file parses without the guard.
        let res2 = convert(&pdf, false, None, 0);
        assert!(res2.is_ok() || matches!(res2, Err(PdfError::Corrupt(_))));
    }

    /// A page that draws picture 4, with its text in stream 5.
    fn picture_page(text_stream: Vec<u8>, picture_mb: usize) -> Vec<u8> {
        one_page_pdf(
            "/Contents 5 0 R /Resources << /XObject << /Im0 4 0 R >> /Font << /F1 6 0 R >> >>",
            vec![
                flate_zeros(IMAGE, picture_mb * MB),
                text_stream,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
        )
    }

    fn text_stream() -> Vec<u8> {
        // Enough lines that the page does not count as a scan.
        let lines = "(Fit the rotor head and tighten both screws evenly.) Tj T* ".repeat(20);
        let ops = format!("q 100 0 0 100 0 0 cm /Im0 Do Q BT /F1 12 Tf 14 TL 72 700 Td {lines} ET");
        format!("<< /Length {} >>\nstream\n{ops}\nendstream", ops.len()).into_bytes()
    }

    #[test]
    fn a_file_over_the_cap_only_for_its_pictures_still_gives_its_text() {
        let pdf = picture_page(text_stream(), 2);
        let guarded = convert(&pdf, false, None, MB).unwrap().markdown;
        assert!(guarded.contains("Fit the rotor head"), "{guarded}");
        assert_eq!(guarded, convert(&pdf, false, None, 0).unwrap().markdown);

        // Pictures that fit leave the file as it came.
        let checked = check_decompression_bomb(&pdf, 3 * MB).unwrap();
        assert!(matches!(checked, Cow::Borrowed(b) if b == pdf));
    }

    #[test]
    fn a_bomb_beside_a_picture_is_still_refused() {
        let pdf = picture_page(flate_zeros("", 2 * MB), 2);
        assert_eq!(check_decompression_bomb(&pdf, MB), Err(PdfError::TooLarge));
    }

    /// The tag is only a claim: whatever else names the stream, its data is
    /// gone from the bytes the parser gets, and nothing else moved.
    #[test]
    fn a_bomb_tagged_as_a_picture_is_gone_from_the_parsed_bytes() {
        for (page, five) in [
            ("/Contents 4 0 R", "null"),
            ("/Contents 5 0 R", "[4 0 R]"),
            (
                "/Resources << /Font << /XObject 5 0 R >> >>",
                "<< /Type /Font /Subtype /Type0 /ToUnicode 4 0 R >>",
            ),
        ] {
            let bomb = flate_zeros(IMAGE, 2 * MB);
            let pdf = one_page_pdf(page, vec![bomb.clone(), five.as_bytes().to_vec()]);
            let checked = check_decompression_bomb(&pdf, MB).unwrap();

            let data = bomb.len() - "\nendstream".len();
            let head = bomb.windows(7).position(|w| w == b"stream\n").unwrap() + 7;
            let at = pdf.windows(bomb.len()).position(|w| w == bomb).unwrap();
            assert!(checked[at + head..at + data].iter().all(|b| *b == 0));
            assert_eq!(checked[..at + head], pdf[..at + head]);
            assert_eq!(checked[at + data..], pdf[at + data..]);
        }
    }

    /// Zeroing can change what the file is. Here the catalog sits in an object
    /// stream tagged as a picture; once that is gone the loader rebuilds the file
    /// by scanning it and finds a bomb the cross-reference table never named.
    #[test]
    fn a_bomb_that_only_loads_without_the_pictures_is_refused() {
        use std::io::Write;
        let catalog = b"1 0 << /Type /Catalog /Pages 2 0 R >>";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(catalog).unwrap();
        let comp = enc.finish().unwrap();
        let mut objstm = format!(
            "<< /Type /ObjStm /Subtype /Image /N 1 /First 4 /Filter /FlateDecode /Length {} >>\nstream\n",
            comp.len()
        )
        .into_bytes();
        objstm.extend_from_slice(&comp);
        objstm.extend_from_slice(b"\nendstream");

        let mut pdf = b"%PDF-1.5\n".to_vec();
        let mut put = |id: u32, body: &[u8]| {
            let at = pdf.len() as u32;
            pdf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
            at
        };
        put(1, b"<< /Type /Catalog /Pages 2 0 R /Extra 7 0 R >>");
        put(7, &flate_zeros("", 2 * MB));
        let pages = put(2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        let page = put(
            3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] /Resources << /XObject << /I 5 0 R >> >> >>",
        );
        let stm = put(4, &objstm);
        let picture = put(5, &flate_zeros(IMAGE, 2 * MB));
        let xref = pdf.len() as u32;
        let rows = [
            (0, 0),
            (2, 4), // object 1 is entry 0 of object stream 4
            (1, pages),
            (1, page),
            (1, stm),
            (1, picture),
            (1, xref),
        ];
        pdf.extend_from_slice(
            b"6 0 obj\n<< /Type /XRef /Size 7 /W [1 4 1] /Root 1 0 R /Length 42 >>\nstream\n",
        );
        for (kind, at) in rows {
            pdf.push(kind);
            pdf.extend_from_slice(&u32::to_be_bytes(at));
            pdf.push(0);
        }
        pdf.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );

        // As it came, only the picture and the object stream are in sight.
        let doc = lopdf::Document::load_mem(&pdf).unwrap();
        assert!(!doc.objects.contains_key(&(7, 0)));
        let blanked = without_pictures(&doc, &pdf);
        let rebuilt = lopdf::Document::load_mem(&blanked).unwrap();
        assert!(rebuilt.objects.contains_key(&(7, 0)));
        assert_eq!(check_decompression_bomb(&pdf, MB), Err(PdfError::TooLarge));
    }
}
