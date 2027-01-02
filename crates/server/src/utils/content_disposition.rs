use std::borrow::Cow;

use crate::core::http_headers::{ContentDisposition, ContentDispositionType};

/// as defined by MSC2702
const ALLOWED_INLINE_CONTENT_TYPES: [&str; 26] = [
    // keep sorted
    "application/json",
    "application/ld+json",
    "audio/aac",
    "audio/flac",
    "audio/mp4",
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
    "audio/wave",
    "audio/webm",
    "audio/x-flac",
    "audio/x-pn-wav",
    "audio/x-wav",
    "image/apng",
    "image/avif",
    "image/gif",
    "image/jpeg",
    "image/png",
    "image/webp",
    "text/css",
    "text/csv",
    "text/plain",
    "video/mp4",
    "video/ogg",
    "video/quicktime",
    "video/webm",
];

pub(crate) const MEDIA_CONTENT_SECURITY_POLICY: &str =
    "sandbox; default-src 'none'; script-src 'none'; form-action 'none'";

/// Parse and normalize an untrusted `Content-Type` header value, falling back
/// to `application/octet-stream` if it is malformed or contains multiple
/// comma-separated media types.
#[must_use]
pub fn sanitize_media_content_type(content_type: Option<&str>) -> String {
    let Some(raw) = content_type.map(str::trim).filter(|s| !s.is_empty()) else {
        return "application/octet-stream".to_owned();
    };
    if raw.contains(',') {
        return "application/octet-stream".to_owned();
    }
    raw.parse::<mime::Mime>()
        .map(|value| value.to_string())
        .unwrap_or_else(|_| "application/octet-stream".to_owned())
}

/// Returns a Content-Disposition of `attachment` or `inline`, depending on the
/// Content-Type against MSC2702 list of safe inline Content-Types
/// (`ALLOWED_INLINE_CONTENT_TYPES`)
#[must_use]
pub fn content_disposition_type(content_type: Option<&str>) -> ContentDispositionType {
    let Some(content_type) = content_type else {
        tracing::info!("no content-type was given, assuming attachment for Content-Disposition");
        return ContentDispositionType::Attachment;
    };

    debug_assert!(
        ALLOWED_INLINE_CONTENT_TYPES.is_sorted(),
        "ALLOWED_INLINE_CONTENT_TYPES is not sorted"
    );

    if content_type.contains(',') {
        return ContentDispositionType::Attachment;
    }

    let essence: Cow<'_, str> = match content_type.trim().parse::<mime::Mime>() {
        Ok(parsed) => parsed.essence_str().to_ascii_lowercase().into(),
        Err(_) => return ContentDispositionType::Attachment,
    };

    if ALLOWED_INLINE_CONTENT_TYPES
        .binary_search(&essence.as_ref())
        .is_ok()
    {
        ContentDispositionType::Inline
    } else {
        ContentDispositionType::Attachment
    }
}

/// sanitises the file name for the Content-Disposition using
/// `sanitize_filename` crate
#[tracing::instrument(level = "debug")]
pub fn sanitise_filename(filename: &str) -> String {
    sanitize_filename::sanitize_with_options(
        filename,
        sanitize_filename::Options {
            truncate: false,
            ..Default::default()
        },
    )
}

/// creates the final Content-Disposition based on whether the filename exists
/// or not, or if a requested filename was specified (media download with
/// filename)
///
/// if filename exists:
/// `Content-Disposition: attachment/inline; filename=filename.ext`
///
/// else: `Content-Disposition: attachment/inline`
pub fn make_content_disposition(
    disposition_type: Option<ContentDispositionType>,
    content_type: Option<&str>,
    filename: Option<&str>,
) -> ContentDisposition {
    let disposition_type =
        disposition_type.unwrap_or_else(|| content_disposition_type(content_type));
    ContentDisposition::new(disposition_type).with_filename(filename.map(sanitise_filename))
}

/// Apply the same browser policy to original files and thumbnail fallbacks.
/// A filename is optional; the security decision never is.
pub(crate) fn apply_download_headers(
    res: &mut salvo::Response,
    content_type: &str,
    filename: Option<&str>,
) -> crate::AppResult<()> {
    let content_type = sanitize_media_content_type(Some(content_type));
    let disposition = make_content_disposition(None, Some(&content_type), filename);
    res.add_header("Content-Type", &content_type, true)?;
    res.add_header("Content-Disposition", disposition.to_string(), true)?;
    res.add_header("X-Content-Type-Options", "nosniff", true)?;
    res.add_header(
        "Content-Security-Policy",
        MEDIA_CONTENT_SECURITY_POLICY,
        true,
    )?;
    res.add_header("Cross-Origin-Resource-Policy", "cross-origin", true)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::make_content_disposition;
    use crate::core::http_headers::ContentDisposition;

    #[test]
    fn unicode_filename_is_safe_in_http_header_and_round_trips() {
        let header = make_content_disposition(None, Some("image/png"), Some("🐔")).to_string();
        assert!(header.is_ascii());
        assert_eq!(
            header
                .parse::<ContentDisposition>()
                .unwrap()
                .filename
                .as_deref(),
            Some("🐔")
        );
    }

    #[test]
    fn comma_separated_content_type_never_renders_inline_and_sets_csp() {
        use crate::core::http_headers::ContentDispositionType;

        for smuggled in [
            "text/plain; x=1, text/html",
            "image/png, image/svg+xml",
            "text/html",
            "image/svg+xml",
        ] {
            assert_eq!(
                super::content_disposition_type(Some(smuggled)),
                ContentDispositionType::Attachment,
                "{smuggled}"
            );
        }
        assert_eq!(
            super::sanitize_media_content_type(Some("text/plain; x=1, text/html")),
            "application/octet-stream"
        );
        let mut res = salvo::Response::new();
        super::apply_download_headers(&mut res, "text/plain; x=1, text/html", None).unwrap();
        assert_eq!(res.headers()["Content-Type"], "application/octet-stream");
        assert_eq!(res.headers()["Content-Disposition"], "attachment");
        assert_eq!(
            res.headers()["Content-Security-Policy"],
            super::MEDIA_CONTENT_SECURITY_POLICY
        );
        assert_eq!(
            res.headers()["Cross-Origin-Resource-Policy"],
            "cross-origin"
        );
        assert_eq!(res.headers()["X-Content-Type-Options"], "nosniff");
    }

    #[test]
    fn string_sanitisation() {
        const SAMPLE: &str = "🏳️‍⚧️this\\r\\n įs \r\\n ä \\r\nstrïng 🥴that\n\r \
		                      ../../../../../../../may be\r\n malicious🏳️‍⚧️";
        const SANITISED: &str = "🏳️‍⚧️thisrn įs n ä rstrïng 🥴that ..............may be malicious🏳️‍⚧️";

        let options = sanitize_filename::Options {
            windows: true,
            truncate: true,
            replacement: "",
        };

        // cargo test -- --nocapture
        println!("{SAMPLE}");
        println!(
            "{}",
            sanitize_filename::sanitize_with_options(SAMPLE, options.clone())
        );
        println!("{SAMPLE:?}");
        println!(
            "{:?}",
            sanitize_filename::sanitize_with_options(SAMPLE, options.clone())
        );

        assert_eq!(
            SANITISED,
            sanitize_filename::sanitize_with_options(SAMPLE, options.clone())
        );
    }

    // #[test]
    // fn empty_sanitisation() {
    //     use crate::EMPTY;

    //     let result = sanitize_filename::sanitize_with_options(
    //         EMPTY,
    //         sanitize_filename::Options {
    //             windows: true,
    //             truncate: true,
    //             replacement: "",
    //         },
    //     );

    //     assert_eq!(EMPTY, result);
    // }
}
