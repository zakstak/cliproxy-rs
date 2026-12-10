//! Tool outputs, documents and media across the retained translation routes (#242,
//! #243). Each expectation follows a documented contract, not Go's or this proxy's
//! output:
//! - OpenAI Responses: `function_call_output.output` and
//!   `custom_tool_call_output.output` are a string or a list of `input_text`,
//!   `input_image` and `input_file` parts; `input_file` carries `file_data`, `file_id`,
//!   `file_url` and `filename`; `input_audio` nests `{"data","format"}` under
//!   `input_audio` (openai-python `ResponseInputAudio`, `ResponseInputFile`).
//! - OpenAI Chat Completions: a `tool` message's content is a string or text parts; a
//!   user message takes `file` (`file_data`, `file_id`, `filename`) and `input_audio`.
//! - Anthropic Messages: a `document` source is `base64` (PDF), `text`, `content`
//!   (text and image blocks), `url` (PDF) or `file` (a Files API ID); `title` and
//!   `context` are shown to the model; `tool_result` content holds text, image and
//!   document blocks.
//! - docs/codex/CONTRACT.md "Translated route" for the strict Codex conversion.
//!
//! A tool output string is the caller's text: it becomes parts only in the legacy
//! stringified image-array form. Content the destination cannot express in a documented
//! shape is refused. Fixtures are small benign payloads (`JVBERi0xLjQ=` is `%PDF-1.4`,
//! `aGVsbG8=` is `hello`).

use cliproxy_internal::format::Format;
use cliproxy_internal::translation::{
    RequestCtx, codex_request, responses_to_chat_completions_body, translate_request,
};
use serde_json::{Value, json};

const PDF: &str = "JVBERi0xLjQ=";

fn ctx() -> RequestCtx<'static> {
    RequestCtx {
        registry: None,
        model: "chosen",
        stream: false,
        tool_search: false,
        system_turns: false,
    }
}

/// The registered pair, as the xAI and Meta executors and the Claude executor use it.
fn registered(from: Format, to: Format, body: &Value) -> Result<Value, String> {
    let raw = serde_json::to_vec(body).unwrap();
    translate_request(from, to, &ctx(), &raw)
        .map(|out| serde_json::from_slice(&out).unwrap())
        .map_err(|e| e.0)
}

/// The Codex translated route's strict conversion.
fn strict(from: Format, body: &Value) -> Result<Value, String> {
    let raw = serde_json::to_vec(body).unwrap();
    codex_request(from, &ctx(), &raw)
        .expect("a strict pair")
        .map(|out| serde_json::from_slice(&out).unwrap())
        .map_err(|e| e.0)
}

/// A Responses-shaped body on the Chat Completions route.
fn chat_route(body: &Value) -> Result<Value, String> {
    let raw = serde_json::to_vec(body).unwrap();
    responses_to_chat_completions_body("chosen", &raw, false)
        .map(|out| serde_json::from_slice(&out).unwrap())
        .map_err(|e| e.0)
}

fn refused(result: Result<Value, String>, part: &str) {
    match result {
        Ok(out) => panic!("expected a refusal naming {part:?}, got {out}"),
        Err(message) => assert!(message.contains(part), "{part:?} not in {message:?}"),
    }
}

fn messages_with_role<'a>(chat: &'a Value, role: &str) -> Vec<&'a Value> {
    chat["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == role)
        .collect()
}

fn items<'a>(responses: &'a Value, kind: &str) -> Vec<&'a Value> {
    responses["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == kind)
        .collect()
}

// ---------------------------------------------------------------------------------------
// #242: tool output strings

/// The three ways a Responses tool output reaches Chat: a function call's output, a
/// custom tool call's output, and an output with no call (a user message).
#[derive(Clone, Copy, Debug)]
enum Output {
    Function,
    Custom,
    Orphan,
}

const OUTPUTS: [Output; 3] = [Output::Function, Output::Custom, Output::Orphan];

fn responses_with_output(kind: Output, output: Value) -> Value {
    let input = match kind {
        Output::Function => json!([
            {"type":"message","role":"user","content":"list it"},
            {"type":"function_call","call_id":"call-1","name":"list_dir","arguments":"{}"},
            {"type":"function_call_output","call_id":"call-1","output":output}
        ]),
        Output::Custom => json!([
            {"type":"message","role":"user","content":"list it"},
            {"type":"custom_tool_call","call_id":"call-1","name":"shell","input":"ls"},
            {"type":"custom_tool_call_output","call_id":"call-1","output":output}
        ]),
        Output::Orphan => json!([
            {"type":"message","role":"user","content":"list it"},
            {"type":"function_call_output","call_id":"call-none","output":output}
        ]),
    };
    json!({"model":"m","tools":[
        {"type":"function","name":"list_dir","parameters":{"type":"object"}},
        {"type":"custom","name":"shell"}
    ],"input":input})
}

/// The Chat content the output became.
fn output_content(kind: Output, chat: &Value) -> Value {
    match kind {
        Output::Function | Output::Custom => messages_with_role(chat, "tool")[0]["content"].clone(),
        Output::Orphan => messages_with_role(chat, "user")[1]["content"].clone(),
    }
}

/// Ordinary tool text that happens to be JSON, or to mention images, is sent as the
/// string the tool returned, on every output kind.
#[test]
fn json_shaped_tool_output_strings_stay_the_callers_text() {
    let strings = [
        r#"[{"type":"file","name":".gitignore","path":".gitignore","size":194},{"type":"dir","name":"src","path":"src"}]"#,
        r#"{"type":"audio","title":"Intro","duration":215}"#,
        r#"{"type":"video","title":"Clip","duration":42}"#,
        r#"{"type":"file","file_id":"file-abc","filename":"notes.txt"}"#,
        r#"{"type":"input_image","image_url":"https://example.test/photo.png"}"#,
        r#"[{"type":"file","file_id":"file-abc","filename":"notes.txt"}]"#,
        r#"[{"type":"input_text","text":"only text"}]"#,
        r#"[{"type":"input_image","image_url":"https://example.test/a.png"},{"type":"file","name":"a.txt"}]"#,
        r#"[{"type":"input_image","image_url":"not a url"}]"#,
        r#"[{"type":"input_image","image_url":"https://example.test/a.png","detail":"ultra"}]"#,
        "  [ not json ]  ",
        "total 0\nimage.png",
    ];
    for kind in OUTPUTS {
        for text in strings {
            let chat = chat_route(&responses_with_output(kind, json!(text))).unwrap();
            assert_eq!(output_content(kind, &chat), json!(text), "{kind:?}: {chat}");
        }
    }
}

/// The legacy form, a JSON-encoded array of text and image parts with a usable image,
/// still becomes Chat text and image parts.
#[test]
fn legacy_stringified_image_arrays_become_parts() {
    let legacy = json!([
        {"type":"input_text","text":"see"},
        {"type":"input_image","image_url":"https://example.test/cat.png","detail":"low"}
    ])
    .to_string();
    let want = json!([
        {"type":"text","text":"see"},
        {"type":"image_url","image_url":{"url":"https://example.test/cat.png","detail":"low"}}
    ]);
    for kind in OUTPUTS {
        let chat = chat_route(&responses_with_output(kind, json!(legacy))).unwrap();
        assert_eq!(output_content(kind, &chat), want, "{kind:?}: {chat}");
    }
}

/// Native output arrays keep their parts: text, images, and files, which the Chat
/// body carries in place for the upstream's converter. Audio and video are refused.
#[test]
fn native_tool_output_arrays_keep_text_images_and_files() {
    for kind in OUTPUTS {
        let text = json!([{"type":"input_text","text":"line one"},{"type":"input_text","text":"line two"}]);
        let chat = chat_route(&responses_with_output(kind, text)).unwrap();
        assert_eq!(
            output_content(kind, &chat),
            json!([{"type":"text","text":"line one"},{"type":"text","text":"line two"}]),
            "{kind:?}"
        );
        let image = json!([{"type":"input_text","text":"see"},{"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="}]);
        let chat = chat_route(&responses_with_output(kind, image)).unwrap();
        assert_eq!(
            output_content(kind, &chat),
            json!([{"type":"text","text":"see"},{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}}]),
            "{kind:?}"
        );
        let file = json!([
            {"type":"input_text","text":"report"},
            {"type":"input_file","filename":"report.pdf","file_data":format!("data:application/pdf;base64,{PDF}")},
            {"type":"input_file","file_id":"file-abc"},
            {"type":"input_file","file_url":"https://example.test/paper.pdf"}
        ]);
        let chat = chat_route(&responses_with_output(kind, file)).unwrap();
        assert_eq!(
            output_content(kind, &chat),
            json!([
                {"type":"text","text":"report"},
                {"type":"file","file":{"file_data":format!("data:application/pdf;base64,{PDF}"),"filename":"report.pdf"}},
                {"type":"file","file":{"file_id":"file-abc"}},
                {"type":"file","file":{"file_url":"https://example.test/paper.pdf"}}
            ]),
            "{kind:?}"
        );
        for (part, name) in [
            (
                json!({"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}}),
                "input_audio",
            ),
            (
                json!({"type":"input_video","video_url":"https://example.test/v.mp4"}),
                "input_video",
            ),
            (
                json!({"type":"video_url","video_url":{"url":"https://example.test/v.mp4"}}),
                "video_url",
            ),
            (
                json!({"type":"input_file","filename":"empty.pdf"}),
                "input_file in a tool output without file_id, file_data or file_url",
            ),
            (
                json!({"type":"input_image","file_id":"file-img"}),
                "input_image in a tool output without a usable image_url",
            ),
            (
                json!({"type":"input_image","image_url":"data:image/png;base64,"}),
                "input_image in a tool output without a usable image_url",
            ),
        ] {
            let body = responses_with_output(kind, json!([{"type":"input_text","text":"x"}, part]));
            refused(chat_route(&body), name);
            refused(registered(Format::OpenAIResponse, Format::OpenAI, &body), name);
        }
    }
}

/// The Chat body a Responses-shaped request becomes keeps a tool's JSON text and its
/// files through each upstream's converter.
#[test]
fn chat_route_outputs_reach_codex_and_claude_as_sent() {
    let listing = r#"[{"type":"file","name":"a.png"},{"type":"input_image","image_url":"https://example.test/a.png"}]"#;
    let chat = chat_route(&responses_with_output(Output::Function, json!(listing))).unwrap();
    for codex in [
        registered(Format::OpenAI, Format::Codex, &chat).unwrap(),
        strict(Format::OpenAI, &chat).unwrap(),
    ] {
        assert_eq!(items(&codex, "function_call_output")[0]["output"], listing, "{codex}");
    }
    let claude = registered(Format::OpenAI, Format::Claude, &chat).unwrap();
    assert_eq!(claude["messages"][2]["content"][0]["content"], listing, "{claude}");

    let file =
        json!([{"type":"input_file","filename":"report.pdf","file_data":format!("data:application/pdf;base64,{PDF}")}]);
    let chat = chat_route(&responses_with_output(Output::Function, file)).unwrap();
    for codex in [
        registered(Format::OpenAI, Format::Codex, &chat).unwrap(),
        strict(Format::OpenAI, &chat).unwrap(),
    ] {
        assert_eq!(
            items(&codex, "function_call_output")[0]["output"],
            json!([{"type":"input_file","file_data":format!("data:application/pdf;base64,{PDF}"),"filename":"report.pdf"}]),
            "{codex}"
        );
    }
    let claude = registered(Format::OpenAI, Format::Claude, &chat).unwrap();
    assert_eq!(
        claude["messages"][2]["content"][0]["content"],
        json!([{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":PDF}}]),
        "{claude}"
    );

    let url = json!([{"type":"input_file","file_url":"https://example.test/paper.pdf"}]);
    let chat = chat_route(&responses_with_output(Output::Function, url)).unwrap();
    for codex in [
        registered(Format::OpenAI, Format::Codex, &chat).unwrap(),
        strict(Format::OpenAI, &chat).unwrap(),
    ] {
        assert_eq!(
            items(&codex, "function_call_output")[0]["output"],
            json!([{"type":"input_file","file_url":"https://example.test/paper.pdf"}]),
            "{codex}"
        );
    }
    let claude = registered(Format::OpenAI, Format::Claude, &chat).unwrap();
    assert_eq!(
        claude["messages"][2]["content"][0]["content"],
        json!([{"type":"document","source":{"type":"url","url":"https://example.test/paper.pdf"}}]),
        "{claude}"
    );
    // An OpenAI file ID is readable by Codex only.
    let id = json!([{"type":"input_text","text":"x"},{"type":"input_file","file_id":"file-abc"}]);
    let chat = chat_route(&responses_with_output(Output::Function, id)).unwrap();
    refused(
        registered(Format::OpenAI, Format::Claude, &chat),
        "file in a tool message",
    );
}

fn chat_with_tool_content(content: Value) -> Value {
    json!({"model":"m","messages":[
        {"role":"user","content":"look"},
        {"role":"assistant","content":null,"tool_calls":[
            {"id":"call-1","type":"function","function":{"name":"list_dir","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"call-1","content":content}
    ],"tools":[{"type":"function","function":{"name":"list_dir","parameters":{"type":"object"}}}]})
}

/// A Chat tool message's JSON text reaches Codex as the string the tool returned on the
/// registered pair too (the translated route keeps every string); only the legacy image
/// array becomes parts, with the URL and detail the recognizer checked.
#[test]
fn chat_tool_strings_reach_codex_as_text() {
    let listing =
        r#"[{"type":"file","name":".gitignore"},{"type":"input_image","image_url":"https://example.test/a.png"}]"#;
    let codex = registered(Format::OpenAI, Format::Codex, &chat_with_tool_content(json!(listing))).unwrap();
    assert_eq!(items(&codex, "function_call_output")[0]["output"], listing);
    let legacy = r#"[{"type":"text","text":"see"},{"type":"image_url","image_url":{"url":" https://example.test/a.png ","detail":"ORIGINAL"}}]"#;
    let codex = registered(Format::OpenAI, Format::Codex, &chat_with_tool_content(json!(legacy))).unwrap();
    assert_eq!(
        items(&codex, "function_call_output")[0]["output"],
        json!([
            {"type":"input_text","text":"see"},
            {"type":"input_image","image_url":"https://example.test/a.png","detail":"original"}
        ])
    );
    let codex = strict(Format::OpenAI, &chat_with_tool_content(json!(legacy))).unwrap();
    assert_eq!(items(&codex, "function_call_output")[0]["output"], legacy);
}

// ---------------------------------------------------------------------------------------
// #243: audio

/// Chat audio reaches Codex as the pinned first-party client sends inline audio: an
/// `input_audio` part with a data URL (`protocol/src/models.rs` `AudioReference`). A
/// format Chat does not name cannot become a media type and is refused.
#[test]
fn chat_audio_reaches_codex_as_a_data_url() {
    let body = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"text","text":"transcribe"},
        {"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}}
    ]}]});
    for codex in [
        registered(Format::OpenAI, Format::Codex, &body).unwrap(),
        strict(Format::OpenAI, &body).unwrap(),
    ] {
        assert_eq!(
            codex["input"][0]["content"][1],
            json!({"type":"input_audio","audio_url":"data:audio/wav;base64,UklGRg=="}),
            "{codex}"
        );
    }
    let mp3 = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"input_audio","input_audio":{"data":"SUQzBA==","format":"mp3"}}
    ]}]});
    let codex = strict(Format::OpenAI, &mp3).unwrap();
    assert_eq!(
        codex["input"][0]["content"][0],
        json!({"type":"input_audio","audio_url":"data:audio/mpeg;base64,SUQzBA=="})
    );
    let flac = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"text","text":"transcribe"},
        {"type":"input_audio","input_audio":{"data":"ZkxhQw==","format":"flac"}}
    ]}]});
    refused(strict(Format::OpenAI, &flac), "input_audio without a wav or mp3 format");
}

/// Audio in a tool message has no place in a Responses call output or a Claude
/// tool_result, so the request is refused instead of sending the base64 as text.
#[test]
fn tool_message_audio_is_refused() {
    let body = chat_with_tool_content(json!([
        {"type":"text","text":"recorded"},
        {"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}}
    ]));
    refused(
        registered(Format::OpenAI, Format::Codex, &body),
        "input_audio in a tool message",
    );
    refused(strict(Format::OpenAI, &body), "input_audio in a tool message");
    refused(
        registered(Format::OpenAI, Format::Claude, &body),
        "input_audio in a tool message",
    );
}

// ---------------------------------------------------------------------------------------
// #243: Claude documents to Codex

fn claude_user(content: Value) -> Value {
    json!({"model":"m","max_tokens":64,"messages":[{"role":"user","content":content}]})
}

/// Every Anthropic document source Codex can read reaches it: text and content
/// documents as their text and images, a PDF as an inline file, a PDF URL as a file
/// URL, each led by its title and context.
#[test]
fn claude_documents_reach_codex_in_documented_shapes() {
    let body = claude_user(json!([
        {"type":"text","text":"summarize"},
        {"type":"document","title":"Notes","context":"From the wiki","source":{"type":"text","media_type":"text/plain","data":"hello"}},
        {"type":"document","title":"Deck","source":{"type":"content","content":[
            {"type":"text","text":"slide one"},
            {"type":"image","source":{"type":"url","url":"https://example.test/fig.png"}}
        ]}},
        {"type":"document","source":{"type":"content","content":"plain content"}},
        {"type":"document","title":"Paper","source":{"type":"base64","media_type":"application/pdf","data":PDF}},
        {"type":"document","source":{"type":"url","url":"https://example.test/paper.pdf"}}
    ]));
    let want = json!([
        {"type":"input_text","text":"summarize"},
        {"type":"input_text","text":"Document: Notes\nContext: From the wiki\nhello"},
        {"type":"input_text","text":"Document: Deck"},
        {"type":"input_text","text":"slide one"},
        {"type":"input_image","image_url":"https://example.test/fig.png"},
        {"type":"input_text","text":"plain content"},
        {"type":"input_text","text":"Document: Paper"},
        {"type":"input_file","file_data":format!("data:application/pdf;base64,{PDF}"),"filename":"document.pdf"},
        {"type":"input_file","file_url":"https://example.test/paper.pdf"}
    ]);
    for codex in [
        registered(Format::Claude, Format::Codex, &body).unwrap(),
        strict(Format::Claude, &body).unwrap(),
    ] {
        assert_eq!(codex["input"][0]["content"], want, "{codex}");
    }
}

/// A document Codex cannot read is refused on the translated route, and on the
/// registered pair when nothing else is left of the turn. Citations, which Responses
/// cannot return, are refused on the translated route.
#[test]
fn unreadable_claude_documents_are_refused() {
    for (document, name) in [
        (
            json!({"type":"document","source":{"type":"file","file_id":"file_011"}}),
            "document with a file source",
        ),
        (
            json!({"type":"document","source":{"type":"base64","media_type":"text/plain","data":"aGVsbG8="}}),
            "base64 document of media type text/plain",
        ),
        (
            json!({"type":"document","source":{"type":"url","url":"ftp://example.test/a.pdf"}}),
            "document whose url is not http(s)",
        ),
        (
            json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":" "}}),
            "text document without data",
        ),
        (
            json!({"type":"document","source":{"type":"content","content":[{"type":"search_result","source":"x"}]}}),
            "search_result in a content document",
        ),
    ] {
        refused(
            strict(
                Format::Claude,
                &claude_user(json!([{"type":"text","text":"read"}, document.clone()])),
            ),
            name,
        );
        refused(
            registered(Format::Claude, Format::Codex, &claude_user(json!([document]))),
            name,
        );
    }
    let cited = claude_user(json!([
        {"type":"document","citations":{"enabled":true},"source":{"type":"text","media_type":"text/plain","data":"hello"}}
    ]));
    refused(strict(Format::Claude, &cited), "document with citations enabled");
    let codex = registered(Format::Claude, Format::Codex, &cited).unwrap();
    assert_eq!(codex["input"][0]["content"][0]["text"], "hello");
}

fn claude_tool_result(content: Value) -> Value {
    json!({"model":"m","max_tokens":64,
    "tools":[{"name":"fetch","input_schema":{"type":"object"}}],
    "messages":[
        {"role":"user","content":"fetch it"},
        {"role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"fetch","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":content}]}
    ]})
}

/// Documents and images in a tool_result become the call's output parts on both
/// conversions; one Codex cannot read is refused rather than dropped or sent as text.
#[test]
fn claude_tool_result_documents_become_output_parts() {
    let body = claude_tool_result(json!([
        {"type":"text","text":"fetched"},
        {"type":"document","source":{"type":"text","media_type":"text/plain","data":"page text"}},
        {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":PDF}},
        {"type":"image","source":{"type":"url","url":"https://example.test/shot.png"}}
    ]));
    let want = json!([
        {"type":"input_text","text":"fetched"},
        {"type":"input_text","text":"page text"},
        {"type":"input_file","file_data":format!("data:application/pdf;base64,{PDF}"),"filename":"document.pdf"},
        {"type":"input_image","image_url":"https://example.test/shot.png"}
    ]);
    for codex in [
        registered(Format::Claude, Format::Codex, &body).unwrap(),
        strict(Format::Claude, &body).unwrap(),
    ] {
        assert_eq!(items(&codex, "function_call_output")[0]["output"], want, "{codex}");
    }
    for block in [
        json!({"type":"document","source":{"type":"file","file_id":"file_011"}}),
        json!({"type":"document","source":{"type":"base64","media_type":"application/msword","data":"0M8R4A=="}}),
        json!({"type":"image","source":{"type":"url","url":"ftp://example.test/shot.png"}}),
    ] {
        let body = claude_tool_result(json!([{"type":"text","text":"fetched"}, block]));
        refused(registered(Format::Claude, Format::Codex, &body), "in a tool_result");
        refused(strict(Format::Claude, &body), "in a tool_result");
    }
}

// ---------------------------------------------------------------------------------------
// #243: OpenAI files to Claude

/// Chat files reach Claude as the document sources Anthropic documents: a PDF (named
/// or recognised by its signature) and plain text, decoded. Other bytes are refused
/// instead of forwarded as a document Anthropic rejects.
#[test]
fn chat_files_reach_claude_as_documented_documents() {
    let body = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"text","text":"read these"},
        {"type":"file","file":{"filename":"a.pdf","file_data":format!("data:application/pdf;base64,{PDF}")}},
        {"type":"file","file":{"filename":"scan.pdf","file_data":PDF}},
        {"type":"file","file":{"filename":"notes.txt","file_data":"data:text/plain;base64,aGVsbG8="}}
    ]}]});
    let claude = registered(Format::OpenAI, Format::Claude, &body).unwrap();
    assert_eq!(
        claude["messages"][0]["content"],
        json!([
            {"type":"text","text":"read these"},
            {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":PDF}},
            {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":PDF}},
            {"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello"}}
        ])
    );
    let docx = json!({"model":"m","messages":[{"role":"user","content":[
        {"type":"text","text":"read this"},
        {"type":"file","file":{"filename":"a.docx","file_data":"data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,UEsDBA=="}}
    ]}]});
    refused(
        registered(Format::OpenAI, Format::Claude, &docx),
        "file of media type application/vnd.openxmlformats",
    );
}

/// Responses files reach Claude the same way, in messages and in tool outputs. Audio,
/// a file Anthropic cannot read and other bytes in a tool output are refused.
#[test]
fn responses_files_reach_claude_as_documented_documents() {
    let body = json!({"model":"m","input":[{"type":"message","role":"user","content":[
        {"type":"input_text","text":"read"},
        {"type":"input_file","filename":"notes.txt","file_data":"data:text/plain;base64,aGVsbG8="},
        {"type":"input_file","file_url":"https://example.test/paper.pdf"}
    ]}]});
    let claude = registered(Format::OpenAIResponse, Format::Claude, &body).unwrap();
    assert_eq!(
        claude["messages"][0]["content"],
        json!([
            {"type":"text","text":"read"},
            {"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello"}},
            {"type":"document","source":{"type":"url","url":"https://example.test/paper.pdf"}}
        ])
    );
    let png = json!({"model":"m","input":[{"type":"message","role":"user","content":[
        {"type":"input_text","text":"read"},
        {"type":"input_file","filename":"a.png","file_data":"data:image/png;base64,iVBORw0KGgo="}
    ]}]});
    refused(
        registered(Format::OpenAIResponse, Format::Claude, &png),
        "file of media type image/png",
    );

    let output = json!([
        {"type":"input_text","text":"fetched"},
        {"type":"input_file","filename":"report.pdf","file_data":format!("data:application/pdf;base64,{PDF}")}
    ]);
    let claude = registered(
        Format::OpenAIResponse,
        Format::Claude,
        &responses_with_output(Output::Function, output),
    )
    .unwrap();
    assert_eq!(
        claude["messages"][2]["content"][0]["content"],
        json!([
            {"type":"text","text":"fetched"},
            {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":PDF}}
        ]),
        "{claude}"
    );
    for (part, name) in [
        (
            json!({"type":"input_audio","input_audio":{"data":"UklGRg==","format":"wav"}}),
            "input_audio in a tool output",
        ),
        (
            json!({"type":"input_file","file_id":"file-abc"}),
            "input_file in a tool output without file_data or an http(s) file_url",
        ),
        (
            json!({"type":"input_file","file_data":"data:application/zip;base64,UEsDBA=="}),
            "file of media type application/zip",
        ),
    ] {
        for kind in [Output::Function, Output::Orphan] {
            let body = responses_with_output(kind, json!([{"type":"input_text","text":"x"}, part.clone()]));
            refused(registered(Format::OpenAIResponse, Format::Claude, &body), name);
        }
    }
}
