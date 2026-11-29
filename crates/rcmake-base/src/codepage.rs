//! Conversion between UTF-8 text and the byte encodings of Windows code pages.
//!
//! A Windows console program, such as `cl /showIncludes`, prints in the console code page.
//! [`decode`] converts such output to UTF-8. [`encode`] gives the bytes that such a program
//! prints for UTF-8 text.
//!
//! The IBM OEM code pages 437, 850, 858, and 863 use tables in this module. ISO 8859-1 (28591)
//! maps each byte to the code point with the same value. The other code pages use the
//! [WHATWG Encoding Standard](https://encoding.spec.whatwg.org/) codecs of [`encoding_rs`].

use encoding_rs::Encoding;

/// The Windows code page identifier of UTF-8.
pub const UTF8: u32 = 65001;

enum Codec {
    Utf8,
    Latin1,
    Oem(&'static [char; 128]),
    Whatwg(&'static Encoding),
}

fn codec(code_page: u32) -> Option<Codec> {
    let whatwg = match code_page {
        UTF8 => return Some(Codec::Utf8),
        28591 => return Some(Codec::Latin1),
        437 => return Some(Codec::Oem(&CP437_HIGH)),
        850 => return Some(Codec::Oem(&CP850_HIGH)),
        858 => return Some(Codec::Oem(&CP858_HIGH)),
        863 => return Some(Codec::Oem(&CP863_HIGH)),
        866 => encoding_rs::IBM866,
        874 => encoding_rs::WINDOWS_874,
        932 => encoding_rs::SHIFT_JIS,
        936 => encoding_rs::GBK,
        949 => encoding_rs::EUC_KR,
        950 => encoding_rs::BIG5,
        1250 => encoding_rs::WINDOWS_1250,
        1251 => encoding_rs::WINDOWS_1251,
        1252 => encoding_rs::WINDOWS_1252,
        1253 => encoding_rs::WINDOWS_1253,
        1254 => encoding_rs::WINDOWS_1254,
        1255 => encoding_rs::WINDOWS_1255,
        1256 => encoding_rs::WINDOWS_1256,
        1257 => encoding_rs::WINDOWS_1257,
        1258 => encoding_rs::WINDOWS_1258,
        10000 => encoding_rs::MACINTOSH,
        10007 => encoding_rs::X_MAC_CYRILLIC,
        20866 => encoding_rs::KOI8_R,
        21866 => encoding_rs::KOI8_U,
        28592 => encoding_rs::ISO_8859_2,
        28593 => encoding_rs::ISO_8859_3,
        28594 => encoding_rs::ISO_8859_4,
        28595 => encoding_rs::ISO_8859_5,
        28596 => encoding_rs::ISO_8859_6,
        28597 => encoding_rs::ISO_8859_7,
        28598 => encoding_rs::ISO_8859_8,
        28603 => encoding_rs::ISO_8859_13,
        28605 => encoding_rs::ISO_8859_15,
        38598 => encoding_rs::ISO_8859_8_I,
        51932 => encoding_rs::EUC_JP,
        54936 => encoding_rs::GB18030,
        _ => return None,
    };
    Some(Codec::Whatwg(whatwg))
}

/// Decode `bytes` from the Windows code page `code_page` to UTF-8.
///
/// A byte sequence that is not valid in `code_page` becomes U+FFFD, as with
/// `MultiByteToWideChar` without `MB_ERR_INVALID_CHARS`. A byte order mark stays in the text.
/// The result is `None` only when this module does not support `code_page`.
#[must_use]
pub fn decode(bytes: &[u8], code_page: u32) -> Option<String> {
    Some(match codec(code_page)? {
        Codec::Utf8 => String::from_utf8_lossy(bytes).into_owned(),
        Codec::Latin1 => bytes.iter().copied().map(char::from).collect(),
        Codec::Oem(table) => bytes
            .iter()
            .map(|&byte| match byte.checked_sub(0x80) {
                None => char::from(byte),
                Some(high) => table
                    .get(usize::from(high))
                    .copied()
                    .unwrap_or(char::REPLACEMENT_CHARACTER),
            })
            .collect(),
        Codec::Whatwg(encoding) => encoding.decode_without_bom_handling(bytes).0.into_owned(),
    })
}

/// Encode `text` in the Windows code page `code_page`.
///
/// The result is `None` when this module does not support `code_page`, or when a character
/// of `text` has no mapping in `code_page`.
#[must_use]
pub fn encode(text: &str, code_page: u32) -> Option<Vec<u8>> {
    match codec(code_page)? {
        Codec::Utf8 => Some(text.as_bytes().to_vec()),
        Codec::Latin1 => text.chars().map(|ch| u8::try_from(ch).ok()).collect(),
        Codec::Oem(table) => text
            .chars()
            .map(|ch| {
                if ch.is_ascii() {
                    u8::try_from(ch).ok()
                } else {
                    let high = table.iter().position(|&mapped| mapped == ch)?;
                    Some(0x80 | u8::try_from(high).ok()?)
                }
            })
            .collect(),
        Codec::Whatwg(encoding) => {
            let (bytes, _, had_errors) = encoding.encode(text);
            (!had_errors).then(|| bytes.into_owned())
        }
    }
}

const CP437_HIGH: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00E4}', '\u{00E0}', '\u{00E5}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{00EC}', '\u{00C4}', '\u{00C5}',
    '\u{00C9}', '\u{00E6}', '\u{00C6}', '\u{00F4}', '\u{00F6}', '\u{00F2}', '\u{00FB}', '\u{00F9}',
    '\u{00FF}', '\u{00D6}', '\u{00DC}', '\u{00A2}', '\u{00A3}', '\u{00A5}', '\u{20A7}', '\u{0192}',
    '\u{00E1}', '\u{00ED}', '\u{00F3}', '\u{00FA}', '\u{00F1}', '\u{00D1}', '\u{00AA}', '\u{00BA}',
    '\u{00BF}', '\u{2310}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00A1}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{2561}', '\u{2562}', '\u{2556}',
    '\u{2555}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{255C}', '\u{255B}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{255E}', '\u{255F}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{2567}',
    '\u{2568}', '\u{2564}', '\u{2565}', '\u{2559}', '\u{2558}', '\u{2552}', '\u{2553}', '\u{256B}',
    '\u{256A}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{258C}', '\u{2590}', '\u{2580}',
    '\u{03B1}', '\u{00DF}', '\u{0393}', '\u{03C0}', '\u{03A3}', '\u{03C3}', '\u{00B5}', '\u{03C4}',
    '\u{03A6}', '\u{0398}', '\u{03A9}', '\u{03B4}', '\u{221E}', '\u{03C6}', '\u{03B5}', '\u{2229}',
    '\u{2261}', '\u{00B1}', '\u{2265}', '\u{2264}', '\u{2320}', '\u{2321}', '\u{00F7}', '\u{2248}',
    '\u{00B0}', '\u{2219}', '\u{00B7}', '\u{221A}', '\u{207F}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

const CP850_HIGH: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00E4}', '\u{00E0}', '\u{00E5}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{00EC}', '\u{00C4}', '\u{00C5}',
    '\u{00C9}', '\u{00E6}', '\u{00C6}', '\u{00F4}', '\u{00F6}', '\u{00F2}', '\u{00FB}', '\u{00F9}',
    '\u{00FF}', '\u{00D6}', '\u{00DC}', '\u{00F8}', '\u{00A3}', '\u{00D8}', '\u{00D7}', '\u{0192}',
    '\u{00E1}', '\u{00ED}', '\u{00F3}', '\u{00FA}', '\u{00F1}', '\u{00D1}', '\u{00AA}', '\u{00BA}',
    '\u{00BF}', '\u{00AE}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00A1}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{00C1}', '\u{00C2}', '\u{00C0}',
    '\u{00A9}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{00A2}', '\u{00A5}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{00E3}', '\u{00C3}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{00A4}',
    '\u{00F0}', '\u{00D0}', '\u{00CA}', '\u{00CB}', '\u{00C8}', '\u{0131}', '\u{00CD}', '\u{00CE}',
    '\u{00CF}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{00A6}', '\u{00CC}', '\u{2580}',
    '\u{00D3}', '\u{00DF}', '\u{00D4}', '\u{00D2}', '\u{00F5}', '\u{00D5}', '\u{00B5}', '\u{00FE}',
    '\u{00DE}', '\u{00DA}', '\u{00DB}', '\u{00D9}', '\u{00FD}', '\u{00DD}', '\u{00AF}', '\u{00B4}',
    '\u{00AD}', '\u{00B1}', '\u{2017}', '\u{00BE}', '\u{00B6}', '\u{00A7}', '\u{00F7}', '\u{00B8}',
    '\u{00B0}', '\u{00A8}', '\u{00B7}', '\u{00B9}', '\u{00B3}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

/// Code page 858 is code page 850 with the euro sign at byte `0xD5` in place of U+0131.
const CP858_HIGH: [char; 128] = {
    let mut table = CP850_HIGH;
    table[0xD5 - 0x80] = '\u{20AC}';
    table
};

const CP863_HIGH: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00C2}', '\u{00E0}', '\u{00B6}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{2017}', '\u{00C0}', '\u{00A7}',
    '\u{00C9}', '\u{00C8}', '\u{00CA}', '\u{00F4}', '\u{00CB}', '\u{00CF}', '\u{00FB}', '\u{00F9}',
    '\u{00A4}', '\u{00D4}', '\u{00DC}', '\u{00A2}', '\u{00A3}', '\u{00D9}', '\u{00DB}', '\u{0192}',
    '\u{00A6}', '\u{00B4}', '\u{00F3}', '\u{00FA}', '\u{00A8}', '\u{00B8}', '\u{00B3}', '\u{00AF}',
    '\u{00CE}', '\u{2310}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00BE}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{2561}', '\u{2562}', '\u{2556}',
    '\u{2555}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{255C}', '\u{255B}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{255E}', '\u{255F}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{2567}',
    '\u{2568}', '\u{2564}', '\u{2565}', '\u{2559}', '\u{2558}', '\u{2552}', '\u{2553}', '\u{256B}',
    '\u{256A}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{258C}', '\u{2590}', '\u{2580}',
    '\u{03B1}', '\u{00DF}', '\u{0393}', '\u{03C0}', '\u{03A3}', '\u{03C3}', '\u{00B5}', '\u{03C4}',
    '\u{03A6}', '\u{0398}', '\u{03A9}', '\u{03B4}', '\u{221E}', '\u{03C6}', '\u{03B5}', '\u{2229}',
    '\u{2261}', '\u{00B1}', '\u{2265}', '\u{2264}', '\u{2320}', '\u{2321}', '\u{00F7}', '\u{2248}',
    '\u{00B0}', '\u{2219}', '\u{00B7}', '\u{221A}', '\u{207F}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

#[cfg(test)]
mod tests {
    use super::{decode, encode};

    const FRENCH_437: &[u8] = b"Remarque\xff: inclusion du fichier\xff:  ";
    const FRENCH: &str = "Remarque\u{a0}: inclusion du fichier\u{a0}:  ";
    const JAPANESE_932: &[u8] = &[
        0x83, 0x81, 0x83, 0x82, 0x3a, 0x20, 0x83, 0x43, 0x83, 0x93, 0x83, 0x4e, 0x83, 0x8b, 0x81,
        0x5b, 0x83, 0x68, 0x20, 0x83, 0x74, 0x83, 0x40, 0x83, 0x43, 0x83, 0x8b, 0x3a, 0x20, 0x20,
    ];
    const JAPANESE: &str = "\u{30e1}\u{30e2}: \u{30a4}\u{30f3}\u{30af}\u{30eb}\u{30fc}\u{30c9} \u{30d5}\u{30a1}\u{30a4}\u{30eb}:  ";
    const CHINESE_54936: &[u8] = &[
        0xd7, 0xa2, 0xd2, 0xe2, 0x3a, 0x20, 0xb0, 0xfc, 0xba, 0xac, 0xce, 0xc4, 0xbc, 0xfe, 0x3a,
        0x20, 0x20,
    ];
    const CHINESE: &str = "\u{6ce8}\u{610f}: \u{5305}\u{542b}\u{6587}\u{4ef6}:  ";

    #[test]
    fn showincludes_prefixes_round_trip_through_their_console_code_pages() {
        for (bytes, text, code_page) in [
            (FRENCH_437, FRENCH, 437),
            (JAPANESE_932, JAPANESE, 932),
            (CHINESE_54936, CHINESE, 54936),
        ] {
            assert_eq!(
                decode(bytes, code_page).as_deref(),
                Some(text),
                "{code_page}"
            );
            assert_eq!(
                encode(text, code_page).as_deref(),
                Some(bytes),
                "{code_page}"
            );
        }
    }

    #[test]
    fn code_page_858_is_code_page_850_with_the_euro_sign() {
        assert_eq!(
            decode(FRENCH_437, 858).as_deref(),
            Some(FRENCH),
            "Remarque\\xff:"
        );
        assert_eq!(encode(FRENCH, 858).as_deref(), Some(FRENCH_437));
        assert_eq!(decode(b"\xd5", 858).as_deref(), Some("\u{20ac}"));
        assert_eq!(encode("\u{20ac}", 858).as_deref(), Some(&b"\xd5"[..]));
        assert_eq!(decode(b"\xd5", 850).as_deref(), Some("\u{131}"));
        assert_eq!(encode("\u{131}", 858), None);
    }

    #[test]
    fn unmappable_characters_and_unknown_code_pages_do_not_encode() {
        assert_eq!(encode("caf\u{e9} \u{65e5}", 437), None);
        assert_eq!(encode("\u{20ac}", 932), None);
        assert_eq!(encode("\u{100}", 28591), None);
        assert_eq!(encode("plain", 12345), None);
        assert_eq!(decode(b"plain", 12345), None);
    }

    #[test]
    fn utf8_and_latin1_keep_text_and_replace_invalid_input() {
        assert_eq!(
            encode(JAPANESE, 65001).as_deref(),
            Some(JAPANESE.as_bytes())
        );
        assert_eq!(decode(b"ok\xff", 65001).as_deref(), Some("ok\u{fffd}"));
        assert_eq!(decode(b"\x80\xe9", 28591).as_deref(), Some("\u{80}\u{e9}"));
        assert_eq!(
            encode("\u{80}\u{e9}", 28591).as_deref(),
            Some(&b"\x80\xe9"[..])
        );
        assert_eq!(decode(b"\x83", 932).as_deref(), Some("\u{fffd}"));
    }

    #[test]
    fn oem_tables_round_trip_every_byte() {
        let bytes: Vec<u8> = (0..=u8::MAX).collect();
        for code_page in [437, 850, 858, 863] {
            let text = decode(&bytes, code_page).unwrap_or_default();
            assert_eq!(text.chars().count(), 256, "{code_page}");
            assert_eq!(encode(&text, code_page), Some(bytes.clone()), "{code_page}");
        }
    }
}
