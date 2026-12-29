// What an upload's first bytes say it is. Only the kinds with an `inline`
// type ever reach a browser as themselves; everything else, HTML, SVG and XML
// above all, stays an octet-stream download. The name and the uploader's
// Content-Type are never consulted: both are whatever the uploader chose.

// How much of a file sniff() needs: a PE header's offset to "PE\0\0" is the
// furthest in, and real ones sit well inside this.
pub(crate) const SNIFF_LEN: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Preview {
    Image,
    Video,
    Audio,
    Pdf,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Inline {
    pub(crate) mime: &'static str,
    pub(crate) preview: Preview,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileKind {
    pub(crate) label: &'static str,
    article: &'static str,
    pub(crate) inline: Option<Inline>,
    extensions: &'static [&'static str],
}

const fn shown(
    label: &'static str,
    article: &'static str,
    mime: &'static str,
    preview: Preview,
    extensions: &'static [&'static str],
) -> FileKind {
    FileKind {
        label,
        article,
        inline: Some(Inline { mime, preview }),
        extensions,
    }
}

const fn program(label: &'static str, extensions: &'static [&'static str]) -> FileKind {
    FileKind {
        label,
        article: "a",
        inline: None,
        extensions,
    }
}

static PNG: FileKind = shown(
    "PNG image",
    "a",
    "image/png",
    Preview::Image,
    &["png", "apng"],
);
static JPEG: FileKind = shown(
    "JPEG image",
    "a",
    "image/jpeg",
    Preview::Image,
    &["jpg", "jpeg", "jpe", "jfif", "pjpeg", "pjp"],
);
static GIF: FileKind = shown("GIF image", "a", "image/gif", Preview::Image, &["gif"]);
static WEBP: FileKind = shown("WebP image", "a", "image/webp", Preview::Image, &["webp"]);
static AVIF: FileKind = shown(
    "AVIF image",
    "an",
    "image/avif",
    Preview::Image,
    &["avif", "avifs"],
);
// Whether an MP4 holds video is in its track boxes, often at the far end, so
// an audio-only file under a video brand still counts as video; <video> plays it.
static MP4: FileKind = shown(
    "MP4 video",
    "an",
    "video/mp4",
    Preview::Video,
    &["mp4", "m4v", "m4a", "m4b"],
);
static WEBM: FileKind = shown(
    "WebM video",
    "a",
    "video/webm",
    Preview::Video,
    &["webm", "mkv"],
);
static MP3: FileKind = shown("MP3 audio", "an", "audio/mpeg", Preview::Audio, &["mp3"]);
static M4A: FileKind = shown(
    "M4A audio",
    "an",
    "audio/mp4",
    Preview::Audio,
    &["m4a", "m4b", "mp4", "aac"],
);
static AAC: FileKind = shown("AAC audio", "an", "audio/aac", Preview::Audio, &["aac"]);
static OGG: FileKind = shown(
    "Ogg audio",
    "an",
    "audio/ogg",
    Preview::Audio,
    &["ogg", "oga", "opus"],
);
static WAV: FileKind = shown(
    "WAV audio",
    "a",
    "audio/wav",
    Preview::Audio,
    &["wav", "wave"],
);
static FLAC: FileKind = shown("FLAC audio", "a", "audio/flac", Preview::Audio, &["flac"]);
static PDF: FileKind = shown(
    "PDF document",
    "a",
    "application/pdf",
    Preview::Pdf,
    &["pdf"],
);
static WINDOWS: FileKind = program(
    "Windows program",
    &[
        "exe", "dll", "sys", "scr", "com", "cpl", "ocx", "efi", "drv", "mui",
    ],
);
static LINUX: FileKind = program(
    "Linux program",
    &["so", "o", "elf", "ko", "axf", "out", "appimage"],
);
static MACOS: FileKind = program("macOS program", &["dylib", "bundle", "o"]);

static KINDS: [&FileKind; 17] = [
    &PNG, &JPEG, &GIF, &WEBP, &AVIF, &MP4, &WEBM, &MP3, &M4A, &AAC, &OGG, &WAV, &FLAC, &PDF,
    &WINDOWS, &LINUX, &MACOS,
];

// Extensions that promise something none of the kinds above is. A name ending
// in one of these, or a kind's own, makes a claim the bytes can contradict; any
// other extension, or none, claims nothing.
const OTHER_EXTENSIONS: &[&str] = &[
    "txt", "md", "csv", "json", "xml", "html", "htm", "svg", "doc", "docx", "xls", "xlsx", "ppt",
    "pptx", "odt", "ods", "odp", "rtf", "zip", "gz", "tgz", "tar", "7z", "rar", "jar", "apk",
    "dmg", "iso", "msi", "bmp", "tif", "tiff", "ico", "heic", "mov", "avi",
];

pub(crate) fn sniff(head: &[u8]) -> Option<&'static FileKind> {
    let has = |offset: usize, magic: &[u8]| {
        head.get(offset..offset.saturating_add(magic.len())) == Some(magic)
    };
    let frame = match head {
        [0xff, b1, b2, ..] => Some((*b1, *b2)),
        _ => None,
    };
    if has(0, b"\x89PNG\r\n\x1a\n") {
        Some(&PNG)
    } else if has(0, b"\xff\xd8\xff") {
        Some(&JPEG)
    } else if has(0, b"GIF87a") || has(0, b"GIF89a") {
        Some(&GIF)
    } else if has(0, b"RIFF") && has(8, b"WEBP") {
        Some(&WEBP)
    } else if has(0, b"RIFF") && has(8, b"WAVE") {
        Some(&WAV)
    } else if has(4, b"ftyp") {
        iso_media(head)
    } else if has(0, b"\x1a\x45\xdf\xa3") && is_webm(head) {
        Some(&WEBM)
    } else if has(0, b"ID3") || frame.is_some_and(|(b1, b2)| is_mp3_frame(b1, b2)) {
        Some(&MP3)
    } else if frame.is_some_and(|(b1, b2)| is_adts_frame(b1, b2)) {
        Some(&AAC)
    } else if has(0, b"OggS") && is_ogg_audio(head) {
        Some(&OGG)
    } else if has(0, b"fLaC") {
        Some(&FLAC)
    } else if has(0, b"%PDF-") {
        Some(&PDF)
    } else if has(0, b"\x7fELF") {
        Some(&LINUX)
    } else if matches!(
        head,
        [0xfe, 0xed, 0xfa, 0xce | 0xcf, ..] | [0xce | 0xcf, 0xfa, 0xed, 0xfe, ..]
    ) || is_universal_binary(head)
    {
        Some(&MACOS)
    } else if has(0, b"MZ") && is_pe(head) {
        Some(&WINDOWS)
    } else {
        None
    }
}

// The ftyp box: size, "ftyp", a major brand, a minor version, then the
// compatible brands. AVIF and HEIC share the HEIF brands mif1 and msf1, and
// HEIC is not on the allowlist.
fn iso_media(head: &[u8]) -> Option<&'static FileKind> {
    let size = u32::from_be_bytes(head.get(..4)?.try_into().ok()?) as usize;
    let ftyp = &head[..size.min(head.len())];
    let (compatible, _) = ftyp.get(16..).unwrap_or_default().as_chunks::<4>();
    let major = ftyp.get(8..12).and_then(|brand| brand.try_into().ok());
    let brands: Vec<&[u8; 4]> = major.into_iter().chain(compatible).collect();
    let any = |names: &[&[u8; 4]]| {
        brands
            .iter()
            .any(|brand| names.iter().any(|name| brand == name))
    };
    if any(&[b"avif", b"avis"]) {
        Some(&AVIF)
    } else if any(&[b"mif1", b"msf1"]) {
        None
    } else if any(&[b"M4A ", b"M4B "]) {
        Some(&M4A)
    } else if brands.iter().any(|brand| brand.starts_with(b"iso"))
        || any(&[b"mp41", b"mp42", b"avc1", b"M4V ", b"dash"])
    {
        Some(&MP4)
    } else {
        None
    }
}

// The EBML header names its DocType, 4 bytes long: "webm", where other
// Matroska files say "matroska".
fn is_webm(head: &[u8]) -> bool {
    head.windows(7)
        .take(64)
        .any(|window| window == b"\x42\x82\x84webm")
}

// After 0xFF: the rest of an 11-bit sync, an MPEG version that isn't the
// reserved one, Layer III, and a bitrate and sample rate that are neither
// free-format nor reserved.
fn is_mp3_frame(b1: u8, b2: u8) -> bool {
    let version = (b1 >> 3) & 0b11;
    let layer = (b1 >> 1) & 0b11;
    let bitrate = b2 >> 4;
    let sample_rate = (b2 >> 2) & 0b11;
    b1 & 0xe0 == 0xe0
        && version != 0b01
        && layer == 0b01
        && !matches!(bitrate, 0 | 0xf)
        && sample_rate != 0b11
}

// After 0xFF: the rest of ADTS's 12-bit sync, layer 0, and a defined sample
// rate index.
fn is_adts_frame(b1: u8, b2: u8) -> bool {
    b1 & 0xf6 == 0xf0 && (b2 >> 2) & 0xf < 13
}

// The first packet, past the 27-byte page header and its segment table, names
// the codec. Theora video and Speex are left out: browsers don't play them.
fn is_ogg_audio(head: &[u8]) -> bool {
    let Some(&segments) = head.get(26) else {
        return false;
    };
    let packet = head.get(27 + segments as usize..).unwrap_or_default();
    [&b"OpusHead"[..], b"\x01vorbis", b"\x7fFLAC"]
        .iter()
        .any(|codec| packet.starts_with(codec))
}

// Java class files share 0xCAFEBABE; where a universal binary counts its
// architectures, they have a class file version of 45 or more.
fn is_universal_binary(head: &[u8]) -> bool {
    match head {
        [0xca, 0xfe, 0xba, 0xbe | 0xbf, a, b, c, d, ..] => {
            (1..45).contains(&u32::from_be_bytes([*a, *b, *c, *d]))
        }
        _ => false,
    }
}

// "MZ" also starts plain text; a Windows program's DOS header points at "PE\0\0".
fn is_pe(head: &[u8]) -> bool {
    let Some(offset) = head.get(0x3c..0x40) else {
        return false;
    };
    let offset = u32::from_le_bytes(offset.try_into().unwrap()) as usize;
    head.get(offset..offset.saturating_add(4)) == Some(b"PE\0\0")
}

// A calm note when the name's extension claims something the bytes are not,
// such as a PNG named .pdf or a program named .txt.
pub(crate) fn name_mismatch(filename: &str, kind: &FileKind) -> Option<String> {
    let (_, extension) = filename
        .rsplit_once('.')
        .filter(|(stem, extension)| !stem.is_empty() && !extension.is_empty())?;
    let lower = extension.to_ascii_lowercase();
    let claimed = |extensions: &[&str]| extensions.contains(&lower.as_str());
    let claims_something = OTHER_EXTENSIONS.contains(&lower.as_str())
        || KINDS.iter().any(|known| claimed(known.extensions));
    (claims_something && !claimed(kind.extensions)).then(|| {
        format!(
            "This file's name says .{extension}, but it is {} {}.",
            kind.article, kind.label
        )
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Real minimal headers, as the tools that write these formats lay them out
    pub(crate) const PNG_1X1: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89";
    const JPEG_JFIF: &[u8] =
        b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xdb";
    const JPEG_EXIF: &[u8] = b"\xff\xd8\xff\xe1\x00\x16Exif\x00\x00MM\x00\x2a";
    const GIF87: &[u8] = b"GIF87a\x01\x00\x01\x00\x80\x00\x00";
    const GIF89: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00";
    const WEBP_VP8: &[u8] = b"RIFF\x24\x00\x00\x00WEBPVP8 \x18\x00\x00\x00\x30\x01\x00\x9d\x01\x2a";
    const AVIF_FTYP: &[u8] = b"\x00\x00\x00\x1cftypavif\x00\x00\x00\x00avifmif1miaf";
    // Older encoders put the HEIF brand first and avif among the compatible ones
    const AVIF_MIF1: &[u8] = b"\x00\x00\x00\x1cftypmif1\x00\x00\x00\x00mif1avifmiaf";
    const HEIC: &[u8] = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic";
    const MP4_ISOM: &[u8] = b"\x00\x00\x00\x1cftypisom\x00\x00\x02\x00isomiso2mp41";
    const MP4_MP42: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42mp41";
    const MOV: &[u8] = b"\x00\x00\x00\x14ftypqt  \x00\x00\x02\x00qt  ";
    const M4A_FTYP: &[u8] = b"\x00\x00\x00\x1cftypM4A \x00\x00\x02\x00M4A isomiso2";
    const WEBM_EBML: &[u8] = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x08\x42\x82\x84webm\x42\x87\x81\x04\x42\x85\x81\x02";
    const MKV_EBML: &[u8] = b"\x1a\x45\xdf\xa3\xa3\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x08\x42\x82\x88matroska\x42\x87\x81\x04\x42\x85\x81\x02";
    const MP3_ID3: &[u8] = b"ID3\x04\x00\x00\x00\x00\x00\x23TSSE\x00\x00\x00\x0f\x00\x00\x03Lavf";
    // MPEG-1 Layer III, 128 kbit/s, 44.1 kHz, then MPEG-2 Layer III with no ID3 tag
    const MP3_FRAME: &[u8] = b"\xff\xfb\x90\x64\x00\x00\x00\x00";
    const MP3_MPEG2_FRAME: &[u8] = b"\xff\xf3\x14\xc4\x00\x00\x00\x00";
    const AAC_ADTS: &[u8] = b"\xff\xf1\x50\x80\x02\x1f\xfc";
    const OGG_OPUS: &[u8] = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\xa7\x49\xa9\xfc\x00\x00\x00\x00\x5e\x97\xf4\x82\x01\x13OpusHead\x01\x01\x38\x01\x80\xbb\x00\x00\x00\x00\x00";
    const OGG_VORBIS: &[u8] = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\xd7\x3b\xfa\x01\x00\x00\x00\x00\xe3\x2f\x65\x11\x01\x1e\x01vorbis\x00\x00\x00\x00\x01\x80\xbb\x00\x00";
    const OGG_THEORA: &[u8] = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x2a\x80theora\x03\x02\x01";
    const WAV_PCM: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\x40\x1f\x00\x00\x40\x1f\x00\x00\x01\x00\x08\x00data\x00\x00\x00\x00";
    const FLAC_STREAMINFO: &[u8] = b"fLaC\x00\x00\x00\x22\x10\x00\x10\x00\x00\x00\x0e\x00\x00\x0e\x0a\xc4\x40\xf0\x00\x00\x00\x00";
    const PDF_HEADER: &[u8] = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj\n";
    const ELF_X86_64: &[u8] =
        b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x03\x00\x3e\x00";
    const MACHO_64: &[u8] = b"\xcf\xfa\xed\xfe\x07\x00\x00\x01\x03\x00\x00\x00\x02\x00\x00\x00";
    const MACHO_UNIVERSAL: &[u8] =
        b"\xca\xfe\xba\xbe\x00\x00\x00\x02\x01\x00\x00\x07\x00\x00\x00\x03";
    const JAVA_CLASS: &[u8] = b"\xca\xfe\xba\xbe\x00\x00\x00\x41\x00\x1d\x0a\x00";

    // A DOS header whose e_lfanew points at the PE signature, as linkers write it
    pub(crate) fn windows_exe() -> Vec<u8> {
        let mut exe = vec![0u8; 0x84];
        exe[..2].copy_from_slice(b"MZ");
        exe[0x3c] = 0x80;
        exe[0x80..].copy_from_slice(b"PE\0\0");
        exe
    }

    // One file per inline type: its upload name, bytes, and served type
    pub(crate) fn inline_samples() -> Vec<(&'static str, &'static [u8], &'static str)> {
        vec![
            ("pixel.png", PNG_1X1, "image/png"),
            ("photo.jpg", JPEG_JFIF, "image/jpeg"),
            ("anim.gif", GIF89, "image/gif"),
            ("photo.webp", WEBP_VP8, "image/webp"),
            ("photo.avif", AVIF_FTYP, "image/avif"),
            ("clip.mp4", MP4_ISOM, "video/mp4"),
            ("clip.webm", WEBM_EBML, "video/webm"),
            ("song.mp3", MP3_ID3, "audio/mpeg"),
            ("song.m4a", M4A_FTYP, "audio/mp4"),
            ("song.aac", AAC_ADTS, "audio/aac"),
            ("song.opus", OGG_OPUS, "audio/ogg"),
            ("song.wav", WAV_PCM, "audio/wav"),
            ("song.flac", FLAC_STREAMINFO, "audio/flac"),
            ("doc.pdf", PDF_HEADER, "application/pdf"),
        ]
    }

    pub(crate) const HTML_PAGE: &[u8] =
        b"<!doctype html><html><script>alert(document.domain)</script></html>";

    fn label(bytes: &[u8]) -> Option<&'static str> {
        sniff(bytes).map(|kind| kind.label)
    }

    fn served_as(bytes: &[u8]) -> Option<&'static str> {
        sniff(bytes)
            .and_then(|kind| kind.inline.as_ref())
            .map(|inline| inline.mime)
    }

    #[test]
    fn each_allowlisted_type_is_sniffed_from_its_header() {
        for (name, bytes, mime) in inline_samples() {
            assert_eq!(served_as(bytes), Some(mime), "{name}");
        }
        for (bytes, mime) in [
            (JPEG_EXIF, "image/jpeg"),
            (GIF87, "image/gif"),
            (AVIF_MIF1, "image/avif"),
            (MP4_MP42, "video/mp4"),
            (MP3_FRAME, "audio/mpeg"),
            (MP3_MPEG2_FRAME, "audio/mpeg"),
            (OGG_VORBIS, "audio/ogg"),
        ] {
            assert_eq!(served_as(bytes), Some(mime), "{bytes:02x?}");
        }
    }

    #[test]
    fn each_type_reads_as_its_kind() {
        let labels: Vec<_> = inline_samples()
            .iter()
            .map(|(_, bytes, _)| label(bytes).unwrap())
            .collect();
        assert_eq!(
            labels,
            [
                "PNG image",
                "JPEG image",
                "GIF image",
                "WebP image",
                "AVIF image",
                "MP4 video",
                "WebM video",
                "MP3 audio",
                "M4A audio",
                "AAC audio",
                "Ogg audio",
                "WAV audio",
                "FLAC audio",
                "PDF document",
            ]
        );
    }

    #[test]
    fn programs_are_recognised_but_never_inline() {
        let exe = windows_exe();
        for (bytes, expected) in [
            (exe.as_slice(), "Windows program"),
            (ELF_X86_64, "Linux program"),
            (MACHO_64, "macOS program"),
            (MACHO_UNIVERSAL, "macOS program"),
        ] {
            let kind = sniff(bytes).unwrap_or_else(|| panic!("{expected}"));
            assert_eq!(kind.label, expected);
            assert_eq!(kind.inline, None, "{expected}");
        }
    }

    #[test]
    fn look_alikes_of_a_known_magic_are_not_that_kind() {
        let mz_text = format!("MZ Wallace bag, {}", "x".repeat(100));
        for (what, bytes) in [
            ("text starting MZ", mz_text.as_bytes()),
            ("a DOS header with no PE behind it", &windows_exe()[..0x80]),
            ("a Java class file", JAVA_CLASS),
            ("HEIC", HEIC),
            ("QuickTime", MOV),
            ("Matroska that isn't WebM", MKV_EBML),
            ("Ogg Theora video", OGG_THEORA),
            (
                "RIFF that is neither WebP nor WAV",
                b"RIFF\x24\x00\x00\x00AVI LIST",
            ),
            ("0xFF then a reserved MPEG version", b"\xff\xeb\x90\x64"),
            ("0xFF then a free-format bitrate", b"\xff\xfb\x00\x64"),
        ] {
            assert_eq!(label(bytes), None, "{what}");
        }
    }

    #[test]
    fn html_svg_and_xml_are_never_inline() {
        for (what, bytes) in [
            ("HTML", HTML_PAGE),
            (
                "HTML in caps with a BOM",
                b"\xef\xbb\xbf<HTML><BODY onload=alert(1)>".as_slice(),
            ),
            (
                "SVG",
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>",
            ),
            (
                "XML",
                b"<?xml version=\"1.0\"?><x:script xmlns:x=\"http://www.w3.org/1999/xhtml\"/>",
            ),
            (
                "XHTML",
                b"<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"/>",
            ),
        ] {
            assert_eq!(sniff(bytes), None, "{what}");
        }
    }

    #[test]
    fn empty_and_cut_short_files_are_nothing() {
        let exe = windows_exe();
        let mut samples = inline_samples();
        samples.extend([
            ("exe", exe.as_slice(), ""),
            ("elf", ELF_X86_64, ""),
            ("macho", MACHO_64, ""),
        ]);
        for (name, bytes, _) in samples {
            for len in 0..3 {
                assert_eq!(sniff(&bytes[..len]), None, "{name} cut to {len} bytes");
            }
        }
        for (what, bytes) in [
            ("PNG one byte short of its signature", &PNG_1X1[..7]),
            ("GIF without its version letter", b"GIF89"),
            ("RIFF cut inside WEBP", &WEBP_VP8[..11]),
            ("an ftyp box cut before its brands", &AVIF_FTYP[..10]),
            ("EBML cut before its DocType", &WEBM_EBML[..20]),
            ("an Ogg page cut before its codec", &OGG_OPUS[..27]),
            ("FLAC without its last letter", b"fLa"),
            ("%PDF without the dash", b"%PDF"),
            ("ELF without its last letter", b"\x7fEL"),
            (
                "a universal binary cut before its count",
                &MACHO_UNIVERSAL[..6],
            ),
            ("a DOS header cut before e_lfanew", &exe[..0x3c]),
            ("a DOS header cut inside PE", &exe[..0x82]),
        ] {
            assert_eq!(sniff(bytes), None, "{what}");
        }
    }

    #[test]
    fn a_name_that_claims_another_kind_is_flagged() {
        let exe = windows_exe();
        for (name, bytes, warning) in [
            (
                "invoice.pdf",
                PNG_1X1,
                Some("This file's name says .pdf, but it is a PNG image."),
            ),
            (
                "Invoice.PDF",
                PNG_1X1,
                Some("This file's name says .PDF, but it is a PNG image."),
            ),
            (
                "photo.jpg",
                PNG_1X1,
                Some("This file's name says .jpg, but it is a PNG image."),
            ),
            (
                "song.mp3",
                ELF_X86_64,
                Some("This file's name says .mp3, but it is a Linux program."),
            ),
            (
                "notes.txt",
                exe.as_slice(),
                Some("This file's name says .txt, but it is a Windows program."),
            ),
            (
                "report.docx",
                MACHO_64,
                Some("This file's name says .docx, but it is a macOS program."),
            ),
            (
                "clip.webm",
                MP4_ISOM,
                Some("This file's name says .webm, but it is an MP4 video."),
            ),
            ("setup.exe", exe.as_slice(), None),
            ("pixel.png", PNG_1X1, None),
            ("photo.JPEG", JPEG_JFIF, None),
            ("song.m4a", MP4_ISOM, None),
            ("clip.mkv", WEBM_EBML, None),
            ("libfoo.so", ELF_X86_64, None),
            // Names that claim nothing
            ("tool", ELF_X86_64, None),
            ("node-v20.1.0", ELF_X86_64, None),
            ("blob.bin", PNG_1X1, None),
            (".pdf", PNG_1X1, None),
            ("trailing.", PNG_1X1, None),
        ] {
            let kind = sniff(bytes).unwrap();
            assert_eq!(name_mismatch(name, kind).as_deref(), warning, "{name}");
        }
    }
}
