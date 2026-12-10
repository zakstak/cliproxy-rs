//! Videos handler tests for what one route request cannot reach. Route behaviour is
//! covered in tests/media_contracts.rs.

use super::*;

#[test]
fn routing_keeps_preview_alias() {
    assert_eq!(routing("grok/grok-imagine-video-1.5-preview"), XAI_15_PREVIEW);
    assert_eq!(canonical("grok-imagine-video-1.5-preview"), XAI_15_MODEL);
    assert_eq!(routing("sora-2-pro"), XAI_MODEL);
}

/// `videoAuthBindings`: an expired binding is gone on read, and a write sweeps the
/// expired ones; blank IDs or credentials are never stored.
#[test]
fn bindings_expire() {
    bind("vid-ttl-a", "auth-1", " grok-imagine-video ", Duration::from_secs(60));
    assert_eq!(
        binding(" vid-ttl-a "),
        Some(("auth-1".into(), "grok-imagine-video".into()))
    );
    bind("vid-ttl-b", "auth-2", "m", Duration::ZERO);
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(binding("vid-ttl-b"), None);
    bind("vid-ttl-c", "auth-3", "m", Duration::ZERO);
    std::thread::sleep(Duration::from_millis(5));
    bind("vid-ttl-d", "auth-4", "m", Duration::from_secs(60));
    assert!(!bindings().contains_key("vid-ttl-c"), "a write sweeps expired entries");
    bind("  ", "auth-5", "m", Duration::from_secs(60));
    bind("vid-ttl-e", " ", "m", Duration::from_secs(60));
    assert_eq!(binding("vid-ttl-e"), None);
}

#[test]
// Product policy: The supported video API accepts integer duration inputs and clamps them to the documented provider range.
fn video_durations_clamp_to_the_supported_provider_range() {
    assert_eq!(seconds(""), Ok(4));
    assert_eq!(seconds("  \t"), Ok(4));
    assert_eq!(seconds(" \t+007 "), Ok(7));
    assert_eq!(seconds("+20"), Ok(15));
    assert_eq!(seconds("-3"), Ok(1));
    assert_eq!(seconds("-9223372036854775808"), Ok(1));
    assert_eq!(seconds("9223372036854775807"), Ok(15));
    for bad in ["1.5", "+", "1 2", "9223372036854775808", "-9223372036854775809"] {
        assert_eq!(seconds(bad), Err("seconds must be an integer".into()), "{bad:?}");
    }
}

/// Grok Imagine Video 1.5 Lite (#87) is its own model: accepted under the vendor
/// aliases, routed and reported as itself, never as the 1.5 model or its preview alias.
#[test]
fn lite_is_its_own_model() {
    for model in [
        "grok-imagine-video-1.5-lite",
        "xai/grok-imagine-video-1.5-lite",
        " GROK/Grok-Imagine-Video-1.5-Lite ",
    ] {
        assert!(is_xai(model), "{model}");
        assert_eq!(
            (canonical(model), routing(model)),
            (XAI_15_LITE, XAI_15_LITE),
            "{model}"
        );
    }
    assert!(!is_xai("team/grok-imagine-video-1.5-lite"));
    assert!(!is_xai("grok-imagine-video-1.5-lite-preview"));
}

/// xAI's capability table, by model and mode: Lite takes no reference images.
#[test]
fn documented_mode_support() {
    use ModeSupport::*;
    use VideoMode::*;
    let cases = [
        ("grok-imagine-video", Generate, UpTo("720p")),
        ("grok-imagine-video", References, UpTo("720p")),
        ("sora-2", Generate, UpTo("720p")),
        ("grok-imagine-video-1.5", Generate, UpTo("1080p")),
        ("grok-imagine-video-1.5-preview", Generate, UpTo("1080p")),
        ("grok-imagine-video-1.5", References, UpTo("720p")),
        ("grok-imagine-video-1.5-lite", Generate, UpTo("1080p")),
        ("xai/grok-imagine-video-1.5-lite", References, Unsupported),
    ];
    for (model, mode, want) in cases {
        assert_eq!(mode_support(model, mode), want, "{model} {mode:?}");
    }
    for (raw, want) in [
        ("1080p", "1080p"),
        (" 1080P ", "1080p"),
        ("720p", "720p"),
        ("480p", "480p"),
        ("4k", ""),
        ("", ""),
    ] {
        assert_eq!(resolution(raw), want, "{raw:?}");
    }
}

/// A form body with `fields` in order: `multipart/form-data` text fields or an
/// `application/x-www-form-urlencoded` body, and its `Content-Type`.
fn form(multipart: bool, fields: &[(&str, &str)]) -> (Vec<u8>, HeaderMap) {
    let (body, content_type) = if multipart {
        let mut body = String::new();
        for (name, value) in fields {
            body.push_str(&format!(
                "--BOUNDARY\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            ));
        }
        body.push_str("--BOUNDARY--\r\n");
        (body, "multipart/form-data; boundary=BOUNDARY")
    } else {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        (body, "application/x-www-form-urlencoded")
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    (body.into_bytes(), headers)
}

/// The references a form converts to, then the `reference_images[].url` list the xAI
/// request carries.
fn form_references(multipart: bool, fields: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let mut all = vec![("model", "grok-imagine-video"), ("prompt", "Animate this scene")];
    all.extend_from_slice(fields);
    let (body, headers) = form(multipart, &all);
    let request = create_request_from_form(&headers, None, &body, None).unwrap();
    let strings = |json: &[u8], path: &str| -> Vec<String> {
        gj::get(json, path)
            .array()
            .iter()
            .map(|v| v.str().into_owned())
            .collect()
    };
    let converted = strings(&request, "reference_image_urls");
    let (xai, _) = create_request(&request, "grok-imagine-video").unwrap();
    (converted, strings(&xai, "reference_images.#.url"))
}

/// Repeated `reference_image_urls` and `reference_image_urls[]` fields, JSON arrays and
/// comma lists in both form encodings reach xAI whole and in order (issue #250; Go
/// v8.1.19 d3ec7abe): data URLs and CDN URLs keep their commas, and a single value is
/// split as before where its items are not URLs with commas.
#[test]
fn form_reference_urls_keep_every_url_whole_and_in_order() {
    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";
    const JPEG: &str = "data:image/jpeg;base64,/9j/4AAQSkZJRgABAQAAAQABAAD/";
    const SVG: &str = "data:image/svg+xml,<svg>a,b</svg>";
    const A: &str = "https://example.com/a.png";
    const B: &str = "https://example.com/b.png";
    const CDN: &str = "https://cdn.example.com/cdn-cgi/image/w=800,q=80/a.png";
    const KEY: &str = "reference_image_urls";
    const BRACKETS: &str = "reference_image_urls[]";
    let a_png = format!("[\"{A}\",\"{PNG}\"]");
    let mixed_json = format!(
        "[\"{A}\", null, 123, {{\"url\":\"{PNG}\"}}, {{\"image_url\":{{\"url\":\"{B}\"}}}}, {{\"url\":7}}, \"  \"]"
    );
    let comma_space = format!("{A}, {B}");
    let png_b = format!("{PNG},{B}");
    let a_png_list = format!("{A},{PNG}");
    let png_jpeg = format!("{PNG},{JPEG}");
    let cdn_b = format!("{CDN},{B}");
    let blanks = format!("{A},,{B},");
    let upper = "HTTPS://EXAMPLE.COM/A.PNG,Data:image/png;base64,AAAA,b";
    let one_a = format!("one,{A}");
    let not_json = format!("[{A},{B}");
    // Name, multipart (else urlencoded), fields after model and prompt, references.
    type Case<'a> = (&'a str, bool, Vec<(&'a str, &'a str)>, Vec<&'a str>);
    let cases: Vec<Case> = vec![
        ("single data URL", true, vec![(KEY, PNG)], vec![PNG]),
        ("repeated fields", true, vec![(KEY, A), (KEY, B)], vec![A, B]),
        (
            "bracketed fields",
            true,
            vec![(BRACKETS, A), (BRACKETS, PNG)],
            vec![A, PNG],
        ),
        (
            "urlencoded repeated and bracketed fields",
            false,
            vec![(KEY, A), (KEY, PNG), (BRACKETS, B)],
            vec![A, PNG, B],
        ),
        ("JSON array", true, vec![(KEY, &a_png)], vec![A, PNG]),
        (
            "JSON array of mixed items",
            true,
            vec![(KEY, &mixed_json)],
            vec![A, PNG, B],
        ),
        ("JSON array, urlencoded", false, vec![(KEY, &a_png)], vec![A, PNG]),
        // A JSON array is the way to send a URL that ends in a comma.
        (
            "JSON array keeps a final comma",
            true,
            vec![(KEY, r#"["https://example.com/a,"]"#)],
            vec!["https://example.com/a,"],
        ),
        ("comma list with spaces", false, vec![(KEY, &comma_space)], vec![A, B]),
        ("data URL then URL", false, vec![(KEY, &png_b)], vec![PNG, B]),
        ("URL then data URL", false, vec![(KEY, &a_png_list)], vec![A, PNG]),
        ("two data URLs", false, vec![(KEY, &png_jpeg)], vec![PNG, JPEG]),
        ("data URL with commas in its payload", true, vec![(KEY, SVG)], vec![SVG]),
        ("CDN URL with commas", false, vec![(KEY, &cdn_b)], vec![CDN, B]),
        (
            "consecutive commas inside a URL",
            true,
            vec![(KEY, "https://cdn.example/a,,b.png")],
            vec!["https://cdn.example/a,,b.png"],
        ),
        (
            "consecutive commas inside a data URL",
            true,
            vec![(KEY, "data:image/svg+xml,<svg>a,,b</svg>")],
            vec!["data:image/svg+xml,<svg>a,,b</svg>"],
        ),
        (
            "blank items between and after URLs",
            false,
            vec![(KEY, &blanks)],
            vec![A, B],
        ),
        (
            "schemes in any ASCII case",
            false,
            vec![(KEY, upper)],
            vec!["HTTPS://EXAMPLE.COM/A.PNG", "Data:image/png;base64,AAAA,b"],
        ),
        // Items that are not URLs split at every comma, as a single value always did.
        (
            "plain items",
            true,
            vec![(KEY, " one , two ,, three ")],
            vec!["one", "two", "three"],
        ),
        ("plain item then URL", false, vec![(KEY, &one_a)], vec!["one", A]),
        // A value that only starts like JSON is a comma list.
        (
            "unterminated JSON",
            false,
            vec![(KEY, &not_json)],
            vec!["[https://example.com/a.png", B],
        ),
        ("blank values", true, vec![(KEY, "  "), (BRACKETS, "")], vec![]),
        // Both spellings keep the order they were sent in.
        (
            "interleaved spellings",
            true,
            vec![(BRACKETS, B), (KEY, A), (BRACKETS, PNG)],
            vec![B, A, PNG],
        ),
        (
            "interleaved spellings, urlencoded",
            false,
            vec![(BRACKETS, B), (KEY, A), (BRACKETS, PNG)],
            vec![B, A, PNG],
        ),
    ];
    for (name, multipart, fields, want) in cases {
        let (converted, sent) = form_references(multipart, &fields);
        assert_eq!(converted, want, "{name}: converted");
        assert_eq!(sent, want, "{name}: sent to xAI");
    }
}

/// Repeated values count toward xAI's reference limit like a JSON body's list.
#[test]
fn form_reference_urls_count_toward_the_limit() {
    let urls: Vec<String> = (0..=MAX_REFERENCES)
        .map(|i| format!("https://example.com/{i}.png"))
        .collect();
    let mut fields = vec![("model", "grok-imagine-video"), ("prompt", "a cat")];
    fields.extend(urls.iter().map(|url| ("reference_image_urls", url.as_str())));
    let (body, headers) = form(true, &fields);
    let request = create_request_from_form(&headers, None, &body, None).unwrap();
    assert_eq!(
        gj::get(&request, "reference_image_urls.#").int() as usize,
        MAX_REFERENCES + 1
    );
    assert_eq!(
        create_request(&request, "grok-imagine-video").err(),
        Some(format!(
            "reference_images supports at most {MAX_REFERENCES} images on xAI"
        ))
    );
}
