//! XEP-0084 / XEP-0292 / XEP-0398 wire-conformance tests for the
//! OIDC profile/avatar publish chain.
//!
//! Tests drive the chain through the test-only HTTP endpoint
//! `POST /api/test/profile-publish` (gated on
//! `WADDLE_TEST_FIXED_ACCOUNT_ENABLED=true`, which the harness sets).

use waddle_ws_test_support as ws_common;

use serde_json::json;
use std::time::Duration;
use tokio::sync::Mutex;
use ws_common::{TestServer, WsXmppClient};

const DOMAIN: &str = "localhost";
const ADMIN: &str = "admin";
static TEST_SERIAL: Mutex<()> = Mutex::const_new(());

const NS_PUBSUB: &str = "http://jabber.org/protocol/pubsub";
const NS_VCARD_TEMP: &str = "vcard-temp";
const NS_AVATAR_DATA: &str = "urn:xmpp:avatar:data";
const NS_AVATAR_METADATA: &str = "urn:xmpp:avatar:metadata";
const NS_VCARD4: &str = "urn:ietf:params:xml:ns:vcard-4.0";
const NS_CAPS: &str = "http://jabber.org/protocol/caps";
const NS_DISCO_INFO: &str = "http://jabber.org/protocol/disco#info";
const AVATAR_METADATA_NOTIFY: &str = "urn:xmpp:avatar:metadata+notify";

async fn admin_client(server: &TestServer, resource: &str) -> WsXmppClient {
    let password = server.fixed_account_password().to_string();
    WsXmppClient::connect_and_auth(&server.ws_url(), DOMAIN, ADMIN, &password, resource)
        .await
        .expect("admin connect")
}

async fn iq_get_to(client: &mut WsXmppClient, id: &str, to: &str, body: &str) -> String {
    client
        .send(&format!(
            r#"<iq type="get" id="{id}" to="{to}">{body}</iq>"#
        ))
        .await
        .expect("send iq get");
    client
        .recv_matching(|frame| frame.contains(&format!(r#"id='{id}'"#)) && frame.contains("<iq"))
        .await
        .expect("iq get response")
}

async fn iq_set_to(client: &mut WsXmppClient, id: &str, to: &str, body: &str) -> String {
    client
        .send(&format!(
            r#"<iq type="set" id="{id}" to="{to}">{body}</iq>"#
        ))
        .await
        .expect("send iq set");
    client
        .recv_matching(|frame| frame.contains(&format!(r#"id='{id}'"#)) && frame.contains("<iq"))
        .await
        .expect("iq set response")
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishResp {
    photo_sha1_hex: Option<String>,
    photo_mime: Option<String>,
    photo_bytes_len: Option<usize>,
    published_avatar_data: bool,
    published_avatar_metadata: bool,
    published_avatar_removal: bool,
    mirrored_vcard_temp: bool,
    mirrored_vcard4: bool,
    removed_vcard_temp_photo: bool,
    removed_vcard_temp_fn: bool,
    removed_vcard4_photo: bool,
    removed_vcard4_fn: bool,
}

/// Builder for the test-seam JSON request. The on-the-wire shape
/// matches the typed `PhotoIntentDto` / `NameIntentDto` enums in
/// `profile_publish_route.rs`.
#[derive(Debug, Clone, Default)]
struct PublishReq {
    jid: String,
    photo: Option<serde_json::Value>,
    name: Option<serde_json::Value>,
}

impl PublishReq {
    fn for_jid(jid: impl Into<String>) -> Self {
        Self {
            jid: jid.into(),
            photo: None,
            name: None,
        }
    }
    fn set_photo_url(mut self, url: impl Into<String>) -> Self {
        self.photo = Some(json!({ "setFromUrl": url.into() }));
        self
    }
    fn remove_photo(mut self) -> Self {
        self.photo = Some(json!({ "remove": null }));
        self
    }
    fn set_name(mut self, s: impl Into<String>) -> Self {
        self.name = Some(json!({ "set": s.into() }));
        self
    }
    fn remove_name(mut self) -> Self {
        self.name = Some(json!({ "remove": null }));
        self
    }
    fn to_json(&self) -> serde_json::Value {
        let mut obj = json!({ "jid": self.jid });
        if let Some(ref p) = self.photo {
            obj["photo"] = p.clone();
        }
        if let Some(ref n) = self.name {
            obj["name"] = n.clone();
        }
        obj
    }
}

async fn invoke_profile_publish(server: &TestServer, req: &PublishReq) -> PublishResp {
    let url = format!("{}/api/test/profile-publish", server.http_base_url());
    let client = reqwest::Client::new();
    let resp = client
        .post(&url)
        .header("X-Waddle-Test-Token", server.test_profile_publish_token())
        .json(&req.to_json())
        .send()
        .await
        .expect("POST /api/test/profile-publish");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "test endpoint returned {status}: {body}"
    );
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("decode response failed: {e}: {body}"))
}

/// Variant of [`invoke_profile_publish`] that returns `(status, body)`
/// without panicking on non-2xx.
async fn invoke_profile_publish_raw(
    server: &TestServer,
    req: &PublishReq,
    token: Option<&str>,
) -> (reqwest::StatusCode, String) {
    let url = format!("{}/api/test/profile-publish", server.http_base_url());
    let client = reqwest::Client::new();
    let mut builder = client.post(&url).json(&req.to_json());
    if let Some(t) = token {
        builder = builder.header("X-Waddle-Test-Token", t);
    }
    let resp = builder
        .send()
        .await
        .expect("POST /api/test/profile-publish");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    (status, body)
}

/// Build a 1×1 PNG with the proper signature so the magic-byte
/// check in `fetch.rs` accepts it.
fn tiny_png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89,
    ]
}

/// JPEG fixture — a real 2×2 red square the transcoder can decode.
/// `fetch.rs` re-encodes non-PNG sources to PNG before publish per
/// XEP-0084 §3.2, so the magic-byte prefix alone is no longer
/// sufficient (the decoder rejects truncated JPEGs).
fn tiny_jpeg() -> Vec<u8> {
    let img = image::ImageBuffer::from_pixel(2u32, 2u32, image::Rgb([255u8, 0, 0]));
    let mut out = Vec::new();
    image::DynamicImage::ImageRgb8(img)
        .write_to(
            &mut std::io::Cursor::new(&mut out),
            image::ImageFormat::Jpeg,
        )
        .expect("encoding 2×2 RGB to JPEG must succeed");
    out
}

// ============================================================================
// fn_only_publishes_to_vcard_temp_and_vcard4_with_no_avatar
// ============================================================================

#[tokio::test]
async fn fn_only_publishes_to_vcard_temp_and_vcard4_with_no_avatar() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-fn-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_name("Test FN"),
    )
    .await;
    assert!(
        resp.mirrored_vcard_temp,
        "vcard-temp must be touched: {resp:?}"
    );
    assert!(resp.mirrored_vcard4, "vCard4 PEP must be touched: {resp:?}");
    assert!(!resp.published_avatar_data, "no avatar published: {resp:?}");
    assert!(
        !resp.published_avatar_metadata,
        "no avatar published: {resp:?}"
    );

    let vcard_temp = iq_get_to(
        &mut admin,
        "vcard-temp-fn-1",
        &admin_bare,
        r#"<vCard xmlns="vcard-temp"/>"#,
    )
    .await;
    assert!(
        vcard_temp.contains(NS_VCARD_TEMP)
            && vcard_temp.contains("<FN")
            && vcard_temp.contains("Test FN"),
        "vcard-temp must carry FN per XEP-0398 §3: {vcard_temp}"
    );

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-fn-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        vcard4.contains(NS_VCARD4)
            && vcard4.contains("<fn")
            && vcard4.contains("<text")
            && vcard4.contains("Test FN"),
        "vCard4 PEP must carry <fn><text> per XEP-0292: {vcard4}"
    );

    let _ = admin.close().await;
}

// ============================================================================
// avatar_url_publishes_data_and_metadata_with_real_sha1
// ============================================================================

#[tokio::test]
async fn avatar_url_publishes_data_and_metadata_with_real_sha1() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-bytes-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png_bytes = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/avatar.png"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png_bytes.clone()),
        )
        .mount(&mock)
        .await;

    let avatar_url = format!("{}/avatar.png", mock.uri());
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(&avatar_url),
    )
    .await;

    let sha1 = resp
        .photo_sha1_hex
        .clone()
        .expect("metadata MUST carry the SHA-1 id");
    assert_eq!(resp.photo_mime.as_deref(), Some("image/png"));
    assert_eq!(resp.photo_bytes_len, Some(png_bytes.len()));
    assert!(resp.published_avatar_data && resp.published_avatar_metadata);

    let metadata = iq_get_to(
        &mut admin,
        "avatar-meta-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_METADATA}"/></pubsub>"#),
    )
    .await;
    assert!(
        metadata.contains(NS_AVATAR_METADATA) && metadata.contains(&format!(r#"id='{sha1}'"#)),
        "metadata item MUST be keyed on the SHA-1 of the bytes per XEP-0084 §4.1.1: {metadata}"
    );
    assert!(metadata.contains(r#"type='image/png'"#));
    assert!(!metadata.contains(r#"url="#));

    let data = iq_get_to(
        &mut admin,
        "avatar-data-1",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_DATA}"><item id="{sha1}"/></items></pubsub>"#
        ),
    )
    .await;
    assert!(
        data.contains(NS_AVATAR_DATA) && data.contains(&format!(r#"id='{sha1}'"#)),
        "data item MUST be retrievable by the SHA-1 id: {data}"
    );

    let _ = admin.close().await;
}

// ============================================================================
// avatar_url_jpeg_is_transcoded_to_png_per_xep_0084_3_2
// ============================================================================
//
// Regression for the prod incident traced to issue #363: GitHub
// avatars at `avatars.githubusercontent.com/u/<id>?v=4` are served
// with `Content-Type: image/jpeg` for users whose original avatar
// was a JPEG, and the original PNG-only fetch path rejected them as
// `mime_rejected`.
//
// The fix accepts JPEG (and GIF/WebP) at the fetch boundary AND
// transcodes them to PNG before publish, so the wire payload always
// satisfies XEP-0084 §3.2 ("data node carries image/png only") and
// §4.2 ("one of the formats MUST be image/png to ensure
// interoperability"). This test pins both halves: the publish
// succeeds for a JPEG source, and the metadata advertises
// `image/png` regardless of source MIME.

#[tokio::test]
async fn avatar_url_jpeg_is_transcoded_to_png_per_xep_0084_3_2() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-jpeg-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let jpeg_bytes = tiny_jpeg();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/avatar.jpg"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/jpeg")
                .set_body_bytes(jpeg_bytes.clone()),
        )
        .mount(&mock)
        .await;

    let avatar_url = format!("{}/avatar.jpg", mock.uri());
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(&avatar_url),
    )
    .await;

    let sha1 = resp
        .photo_sha1_hex
        .clone()
        .expect("metadata MUST carry the SHA-1 id");
    assert_eq!(resp.photo_mime.as_deref(), Some("image/png"));
    assert!(resp.published_avatar_data && resp.published_avatar_metadata);

    let metadata = iq_get_to(
        &mut admin,
        "avatar-meta-jpeg-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_METADATA}"/></pubsub>"#),
    )
    .await;
    assert!(
        metadata.contains(NS_AVATAR_METADATA) && metadata.contains(&format!(r#"id='{sha1}'"#)),
        "metadata item MUST be keyed on the SHA-1 of the PNG bytes per XEP-0084 §4.1.1: {metadata}"
    );
    assert!(
        metadata.contains(r#"type='image/png'"#),
        "metadata <info type> MUST be image/png after transcoding (XEP-0084 §3.2 / §4.2): {metadata}"
    );
    assert!(!metadata.contains(r#"type='image/jpeg'"#));
    assert!(!metadata.contains(r#"url="#));

    // Strongest proof the bytes were transcoded: fetch the published
    // data item, base64-decode the `<data>` payload, and assert it
    // starts with the PNG magic-byte signature. A length-comparison
    // would be brittle for tiny fixtures (a 2×2 PNG and JPEG can
    // coincidentally match in size); the magic-byte check is robust
    // because PNG and JPEG signatures are mutually exclusive.
    let data = iq_get_to(
        &mut admin,
        "avatar-data-jpeg-1",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_DATA}"><item id="{sha1}"/></items></pubsub>"#
        ),
    )
    .await;
    let payload = extract_base64_data_payload(&data)
        .unwrap_or_else(|| panic!("data response must carry a <data> element: {data}"));
    let decoded = base64_decode(&payload)
        .unwrap_or_else(|| panic!("data <data> base64 must decode: {payload}"));
    assert!(
        decoded.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "data node bytes MUST start with the PNG magic-byte signature after transcoding (XEP-0084 §3.2)"
    );
    assert_ne!(
        decoded, jpeg_bytes,
        "data node bytes MUST NOT be the source JPEG"
    );

    let _ = admin.close().await;
}

#[cfg(feature = "test-support")]
// Deterministic high-entropy RGB produces a valid ~450 KiB PNG.
fn large_png() -> Vec<u8> {
    let mut seed = 1u32;
    let img = image::RgbImage::from_fn(480, 320, |_, _| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let [r, g, b, _] = seed.to_le_bytes();
        image::Rgb([r, g, b])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png)
        .expect("encode fixture");
    out.into_inner()
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn large_avatar_is_addressed_by_its_resized_hash_and_fits_federation() {
    use super::co_hosted_tenant_federation::{Server, ARRIVES};
    use waddle_s2s::s2s::config::STREAM_CODEC_LIMITS;
    use waddle_server::profile::{
        ensure_pep_profile_published, FetchPolicy, NameIntent, PhotoIntent, ProfilePublishDeps,
        ProfileSource,
    };
    use waddle_xmpp_client::avatar::{request_avatar_with_iq, AvatarId, AvatarRequestFailure};

    let server = Server::hosting().await;
    let _owner = server
        .client("example.com", "example.com", "alex", "web")
        .await;
    let owner = "alex@example.com".parse().expect("owner JID");
    let reader = Mutex::new(
        server
            .client("waddle.rawkode.chat", "rawkode.chat", "gus", "phone")
            .await,
    );
    let png = large_png();
    let limit = STREAM_CODEC_LIMITS.max_stanza_bytes;
    assert!(png.len() <= 512 * 1024);
    assert!(png.len().div_ceil(3) * 4 > limit);

    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png),
        )
        .mount(&mock)
        .await;
    let deps = ProfilePublishDeps {
        state: server.state.clone(),
        fetch_policy: FetchPolicy {
            block_non_global_ips: false,
            allow_http_for_tests: true,
            ..FetchPolicy::default()
        },
    };
    let published = ensure_pep_profile_published(
        &deps,
        &owner,
        ProfileSource::Oidc {
            photo: PhotoIntent::SetFromUrl(mock.uri().parse().expect("mock URL")),
            name: NameIntent::Skip,
        },
    )
    .await
    .expect("publish avatar");

    // Drive the same metadata and data exchange as Flutter across two tenants.
    let avatar = request_avatar_with_iq(&owner, |iq| {
        let reader = &reader;
        async move {
            let mut client = reader.lock().await;
            let id = iq.attr("id").expect("IQ id").to_owned();
            client.send(iq).await;
            let reply = client
                .receives(ARRIVES, |stanza| stanza.attr("id") == Some(id.as_str()))
                .await
                .expect("avatar reply");
            assert_eq!(reply.attr("type"), Some("result"));
            assert!(String::from(&reply).len() < limit);
            Ok::<_, AvatarRequestFailure<()>>(reply)
        }
    })
    .await
    .expect("avatar request")
    .expect("remote photo");
    let AvatarId::Item(id) = avatar.id else {
        panic!("expected a PEP avatar")
    };
    assert_eq!(published.photo_sha1_hex.as_deref(), Some(id.as_str()));
    assert_eq!(published.photo_bytes_len, Some(avatar.data.len()));
    let photo = image::load_from_memory(&avatar.data).expect("decodable image");
    assert_eq!((photo.width(), photo.height()), (256, 171));
}

/// Extract the base64 payload between `<data ...>` and `</data>`
/// from a pubsub items response. Returns `None` if the element is
/// absent. Whitespace is stripped because XEP-0084 §3.2 SHOULDs not
/// inserting line feeds but explicitly accepts them.
fn extract_base64_data_payload(xml: &str) -> Option<String> {
    let open_idx = xml.find("<data ").or_else(|| xml.find("<data>"))?;
    let after_open = open_idx + xml[open_idx..].find('>')? + 1;
    let close_idx = xml[after_open..].find("</data>")? + after_open;
    Some(
        xml[after_open..close_idx]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect(),
    )
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

// ============================================================================
// empty_source_is_no_op
// ============================================================================

#[tokio::test]
async fn empty_source_is_no_op() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let resp = invoke_profile_publish(&server, &PublishReq::for_jid(admin_bare)).await;
    assert!(!resp.published_avatar_data);
    assert!(!resp.published_avatar_metadata);
    assert!(!resp.published_avatar_removal);
    assert!(!resp.mirrored_vcard_temp);
    assert!(!resp.mirrored_vcard4);
}

// ============================================================================
// combined_fn_plus_avatar_publishes_full_chain
// ============================================================================

#[tokio::test]
async fn combined_fn_plus_avatar_publishes_full_chain() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-combo-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;

    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .set_name("Combined")
            .set_photo_url(format!("{}/x.png", mock.uri())),
    )
    .await;
    assert!(resp.published_avatar_data && resp.published_avatar_metadata);
    assert!(resp.mirrored_vcard_temp && resp.mirrored_vcard4);

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-combo-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(vcard4.contains("Combined"), "FN: {vcard4}");
    assert!(
        vcard4.contains("xmpp:")
            && vcard4.contains("?pubsub;action=retrieve;")
            && vcard4.contains(&format!("node={NS_AVATAR_DATA}")),
        "vCard4 photo MUST reference the PEP avatar-data item, not embed bytes inline: {vcard4}"
    );
    assert!(!vcard4.contains("data:image/png;base64,"));

    let _ = admin.close().await;
}

// ============================================================================
// out_of_allowlist_content_type_is_rejected
// ============================================================================
//
// Per RFC 363 the avatar fetch allowlist is `image/png`, `image/jpeg`,
// `image/gif`, `image/webp`. Anything outside that list — including
// older container formats (BMP, TIFF) and the `image/jpg` colloquial
// alias — is rejected at the fetch gate.

#[tokio::test]
async fn out_of_allowlist_content_type_is_rejected() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/bmp")
                .set_body_bytes(b"BM\x00\x00\x00\x00".to_vec()),
        )
        .mount(&mock)
        .await;

    let (status, body) = invoke_profile_publish_raw(
        &server,
        &PublishReq::for_jid(admin_bare).set_photo_url(format!("{}/avatar.bmp", mock.uri())),
        Some(server.test_profile_publish_token()),
    )
    .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "out-of-allowlist MIME is a fetch-policy reject (422), got {status} {body}"
    );
}

// ============================================================================
// png_content_type_with_non_png_bytes_is_rejected
// ============================================================================

#[tokio::test]
async fn png_content_type_with_non_png_bytes_is_rejected() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(
                    b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00"
                        .to_vec(),
                ),
        )
        .mount(&mock)
        .await;

    let (status, body) = invoke_profile_publish_raw(
        &server,
        &PublishReq::for_jid(admin_bare).set_photo_url(format!("{}/lying.png", mock.uri())),
        Some(server.test_profile_publish_token()),
    )
    .await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "magic-byte mismatch is a fetch-policy reject (422), got {status} {body}"
    );
}

// ============================================================================
// same_avatar_published_twice_is_idempotent
// ============================================================================

#[tokio::test]
async fn same_avatar_published_twice_is_idempotent() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-idem-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;
    let url = format!("{}/idem.png", mock.uri());

    let first = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(&url),
    )
    .await;
    let second = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(&url),
    )
    .await;
    assert_eq!(
        first.photo_sha1_hex, second.photo_sha1_hex,
        "identical bytes MUST produce identical SHA-1 ids"
    );

    let sha1 = first.photo_sha1_hex.expect("first publish has hash");
    let metadata = iq_get_to(
        &mut admin,
        "avatar-meta-idem",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_METADATA}"/></pubsub>"#),
    )
    .await;
    assert!(metadata.contains(&format!(r#"id='{sha1}'"#)));
    let _ = admin.close().await;
}

// ============================================================================
// fn_only_after_combined_preserves_photo
// ============================================================================

#[tokio::test]
async fn fn_only_after_combined_preserves_photo() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-preserve-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;

    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .set_name("First Name")
            .set_photo_url(format!("{}/seed.png", mock.uri())),
    )
    .await;
    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_name("Renamed"),
    )
    .await;

    let vcard_temp = iq_get_to(
        &mut admin,
        "vcard-temp-preserve-1",
        &admin_bare,
        r#"<vCard xmlns="vcard-temp"/>"#,
    )
    .await;
    assert!(
        vcard_temp.contains("Renamed") && !vcard_temp.contains("First Name"),
        "FN must be replaced: {vcard_temp}"
    );
    assert!(
        vcard_temp.contains("<PHOTO") && vcard_temp.contains("<BINVAL"),
        "PHOTO must be preserved on FN-only follow-up: {vcard_temp}"
    );

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-preserve-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        vcard4.contains("Renamed")
            && vcard4.contains("<photo")
            && vcard4.contains("?pubsub;action=retrieve;")
            && vcard4.contains(&format!("node={NS_AVATAR_DATA}")),
        "vCard4 must preserve the photo PEP-item URI on FN-only follow-up: {vcard4}"
    );
    let _ = admin.close().await;
}

// ============================================================================
// test_seam_rejects_missing_token
// ============================================================================

#[tokio::test]
async fn test_seam_rejects_missing_token() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let (status, _) = invoke_profile_publish_raw(
        &server,
        &PublishReq::for_jid(admin_bare).set_name("X"),
        None,
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
}

// ============================================================================
// test_seam_rejects_jid_outside_allowlist
// ============================================================================

#[tokio::test]
async fn test_seam_rejects_jid_outside_allowlist() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();

    let (status, _) = invoke_profile_publish_raw(
        &server,
        &PublishReq::for_jid(format!("ghost@{DOMAIN}")).set_name("X"),
        Some(server.test_profile_publish_token()),
    )
    .await;
    assert_eq!(status, reqwest::StatusCode::FORBIDDEN);
}

// ============================================================================
// REMOVAL FLOW TESTS (PR4)
// ============================================================================

// ============================================================================
// avatar_removal_publishes_empty_metadata_and_strips_vcards
// ============================================================================
//
// XEP-0084 §4.3: removal publishes an empty `<metadata/>` element at
// item id `current`. Mirror surfaces (vcard-temp PHOTO, vCard4
// `<photo>`) MUST also be stripped so legacy clients drop their
// cached avatar.

#[tokio::test]
async fn avatar_removal_publishes_empty_metadata_and_strips_vcards() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-rm-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;

    // Seed: set an avatar + name first so removal has prior state.
    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .set_name("Alice")
            .set_photo_url(format!("{}/seed.png", mock.uri())),
    )
    .await;

    // First removal: empty `<metadata/>` published, vCard PHOTO stripped.
    let rm1 =
        invoke_profile_publish(&server, &PublishReq::for_jid(&admin_bare).remove_photo()).await;
    assert!(
        rm1.published_avatar_removal,
        "first removal must publish empty <metadata/>: {rm1:?}"
    );
    assert!(
        rm1.removed_vcard_temp_photo && rm1.removed_vcard4_photo,
        "PHOTO must be stripped from both vcard surfaces: {rm1:?}"
    );
    assert!(
        !rm1.removed_vcard_temp_fn && !rm1.removed_vcard4_fn,
        "FN must be untouched on photo-only removal: {rm1:?}"
    );

    let metadata = iq_get_to(
        &mut admin,
        "avatar-meta-rm-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_METADATA}"/></pubsub>"#),
    )
    .await;
    assert!(
        metadata.contains(r#"id='current'"#)
            && (metadata.contains(r#"<metadata xmlns="urn:xmpp:avatar:metadata"/>"#)
                || metadata.contains(r#"<metadata xmlns='urn:xmpp:avatar:metadata'/>"#)),
        "removal metadata MUST be empty `<metadata xmlns='urn:xmpp:avatar:metadata'/>` at id='current' per XEP-0084 §4.3: {metadata}"
    );

    let vcard_temp = iq_get_to(
        &mut admin,
        "vcard-temp-rm-1",
        &admin_bare,
        r#"<vCard xmlns="vcard-temp"/>"#,
    )
    .await;
    assert!(
        !vcard_temp.contains("<PHOTO"),
        "vcard-temp <PHOTO> must be stripped on removal: {vcard_temp}"
    );

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-rm-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        !vcard4.contains("<photo"),
        "vCard4 <photo> must be stripped on removal: {vcard4}"
    );

    // Second removal: idempotent — empty `<metadata/>` is already
    // published, so no new wire publish should fire.
    let rm2 =
        invoke_profile_publish(&server, &PublishReq::for_jid(&admin_bare).remove_photo()).await;
    assert!(
        !rm2.published_avatar_removal,
        "second removal MUST be idempotent (no extra publish): {rm2:?}"
    );

    let _ = admin.close().await;
}

// ============================================================================
// fn_removal_strips_fn_from_both_vcard_surfaces
// ============================================================================

#[tokio::test]
async fn fn_removal_strips_fn_from_both_vcard_surfaces() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "fn-rm-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_name("To Be Removed"),
    )
    .await;

    let rm = invoke_profile_publish(&server, &PublishReq::for_jid(&admin_bare).remove_name()).await;
    assert!(
        rm.removed_vcard_temp_fn && rm.removed_vcard4_fn,
        "FN must be stripped from both vcard surfaces: {rm:?}"
    );
    assert!(
        !rm.removed_vcard_temp_photo && !rm.removed_vcard4_photo,
        "PHOTO must be untouched on FN-only removal: {rm:?}"
    );

    let vcard_temp = iq_get_to(
        &mut admin,
        "vcard-temp-fnrm-1",
        &admin_bare,
        r#"<vCard xmlns="vcard-temp"/>"#,
    )
    .await;
    assert!(
        !vcard_temp.contains("<FN"),
        "vcard-temp <FN> must be stripped: {vcard_temp}"
    );
    assert!(
        !vcard_temp.contains("To Be Removed"),
        "removed FN value must not linger: {vcard_temp}"
    );

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-fnrm-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        !vcard4.contains("<fn"),
        "vCard4 <fn> must be stripped: {vcard4}"
    );

    let _ = admin.close().await;
}

// ============================================================================
// cross_axis_remove_photo_plus_set_fn_applies_both
// ============================================================================
//
// Cross-axis regression test: when one publish call asks to
// `RemoveIfOidcOwned` PHOTO AND `Set` FN simultaneously, both axes
// must take effect. A prior version of the chain dropped the new
// FN value when paired with photo-removal because the
// `match (photo_op, name_op)` had no `(RemovePublished, NameOp::Set)`
// arm. The current `mirror_*` helpers handle this by computing
// `after_set` from `(photo_set, name_set)` independently and then
// applying the strip pass on top.

#[tokio::test]
async fn cross_axis_remove_photo_plus_set_fn_applies_both() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "cross-axis-1").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;

    // Seed: PHOTO + initial FN.
    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .set_name("Original FN")
            .set_photo_url(format!("{}/seed.png", mock.uri())),
    )
    .await;

    // Single publish: remove PHOTO + set new FN.
    let mixed = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .remove_photo()
            .set_name("Renamed"),
    )
    .await;
    assert!(
        mixed.published_avatar_removal,
        "PHOTO removal must fire: {mixed:?}"
    );
    assert!(
        mixed.removed_vcard_temp_photo && mixed.removed_vcard4_photo,
        "PHOTO must be stripped from both vcard surfaces: {mixed:?}"
    );

    let vcard_temp = iq_get_to(
        &mut admin,
        "vcard-temp-cross-1",
        &admin_bare,
        r#"<vCard xmlns="vcard-temp"/>"#,
    )
    .await;
    assert!(
        !vcard_temp.contains("<PHOTO"),
        "PHOTO stripped: {vcard_temp}"
    );
    assert!(
        vcard_temp.contains("<FN") && vcard_temp.contains("Renamed"),
        "new FN MUST be applied alongside PHOTO removal: {vcard_temp}"
    );
    assert!(
        !vcard_temp.contains("Original FN"),
        "old FN MUST be replaced: {vcard_temp}"
    );

    let vcard4 = iq_get_to(
        &mut admin,
        "vcard4-cross-1",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        !vcard4.contains("<photo") && vcard4.contains("Renamed"),
        "vCard4: photo stripped, new FN applied: {vcard4}"
    );

    let _ = admin.close().await;
}

// ============================================================================
// avatar_removal_no_op_when_no_prior_avatar
// ============================================================================
//
// Trigger discipline: if there's no prior avatar, RemoveIfOidcOwned
// MUST NOT publish an empty `<metadata/>`. First-OIDC-login users
// (who never had an avatar) shouldn't generate spurious removal
// events.

#[tokio::test]
async fn avatar_removal_no_op_when_no_prior_avatar() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let resp =
        invoke_profile_publish(&server, &PublishReq::for_jid(admin_bare).remove_photo()).await;
    assert!(
        !resp.published_avatar_removal,
        "no prior avatar => no removal publish: {resp:?}"
    );
}

// ============================================================================
// avatar_removal_fans_out_empty_metadata_event_to_subscriber
// ============================================================================
//
// XEP-0163 §3 / XEP-0060 §7.1: subscribers MUST receive a
// `<message><event>` notification when a PEP item is published —
// including the XEP-0084 §4.3 empty-`<metadata/>` removal shape.
// Without explicit fan-out (the load-bearing PR3 fix) the removal
// is silent. This is the regression test for that wiring.

const NS_PUBSUB_EVENT: &str = "http://jabber.org/protocol/pubsub#event";

#[tokio::test]
async fn avatar_removal_fans_out_empty_metadata_event_to_subscriber() {
    use std::time::Duration;
    let _serial = TEST_SERIAL.lock().await;
    let bob_password = format!("ws-test-bob-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[("bob", bob_password.as_str())]);
    let admin = admin_client(&server, "avatar-fanout-admin").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");
    let bob_bare = format!("bob@{DOMAIN}");

    // Seed an avatar so the metadata node exists with `oidc_pep_node_config`
    // (Open access, max_items=1) — without this, bob's <subscribe/> would
    // be denied.
    let png = tiny_png();
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(png.clone()),
        )
        .mount(&mock)
        .await;
    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(format!("{}/seed.png", mock.uri())),
    )
    .await;

    // Bob subscribes to admin's avatar-metadata node via plain
    // XEP-0060 `<subscribe/>`. Open access lets any peer subscribe.
    let mut bob = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "bob",
        &bob_password,
        "avatar-fanout-bob",
    )
    .await
    .expect("bob connect");
    let sub_resp = iq_set_to(
        &mut bob,
        "avatar-fanout-sub",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><subscribe node="{NS_AVATAR_METADATA}" jid="{bob_bare}"/></pubsub>"#
        ),
    )
    .await;
    assert!(
        sub_resp.contains(r#"type='result'"#),
        "subscribe must succeed (Open access): {sub_resp}"
    );
    // XEP-0163 §4: the new subscriber is first sent the last published
    // item, the seeded avatar's metadata, with a XEP-0203 delay.
    let replay = wait_for_event_message(&mut bob, NS_AVATAR_METADATA, Duration::from_secs(2))
        .await
        .expect("bob receives the last published metadata on subscribing");
    assert!(
        replay.contains("<info") && replay.contains("urn:xmpp:delay"),
        "replay carries the seeded avatar metadata with a delay: {replay}"
    );

    // OIDC removal — empty `<metadata/>` published; fan-out MUST
    // deliver the event to bob.
    let rm =
        invoke_profile_publish(&server, &PublishReq::for_jid(&admin_bare).remove_photo()).await;
    assert!(rm.published_avatar_removal, "removal must publish: {rm:?}");

    // Bob receives the `<message><event>` carrying the empty
    // `<metadata/>` payload at item id `current`.
    let event = wait_for_event_message(&mut bob, NS_AVATAR_METADATA, Duration::from_secs(2))
        .await
        .expect("bob MUST receive the empty-metadata fan-out event");
    assert!(
        event.contains(r#"id='current'"#) || event.contains(r#"id='current'"#),
        "fan-out item id must be `current` per §4.3: {event}"
    );
    assert!(
        event.contains(r#"<metadata xmlns="urn:xmpp:avatar:metadata"/>"#)
            || event.contains(r#"<metadata xmlns='urn:xmpp:avatar:metadata'/>"#),
        "fan-out payload MUST be the empty `<metadata/>` removal shape: {event}"
    );

    let _ = bob.close().await;
    let _ = admin.close().await;
}

async fn wait_for_event_message(
    client: &mut WsXmppClient,
    node: &str,
    dur: std::time::Duration,
) -> Option<String> {
    let deadline = std::time::Instant::now() + dur;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match client.recv_timeout(remaining).await {
            Ok(frame) => {
                if frame.contains("<message")
                    && frame.contains(NS_PUBSUB_EVENT)
                    && (frame.contains(&format!(r#"node='{node}'"#))
                        || frame.contains(&format!(r#"node='{node}'"#)))
                {
                    return Some(frame);
                }
            }
            Err(_) => return None,
        }
    }
}

fn caps_verification_string(features: &[&str]) -> String {
    use waddle_xmpp::disco::info::{Feature, Identity};
    use waddle_xmpp::xep::xep0115::compute_caps_hash;

    let identities = vec![Identity::new("client", "pc", Some("Bob's Client"))];
    let features: Vec<Feature> = features
        .iter()
        .map(|feature| Feature::new(feature))
        .collect();
    compute_caps_hash(&identities, &features)
}

fn extract_iq_id(frame: &str) -> String {
    ws_common::extract_attr_after(frame, "<iq", "id").expect("iq has id attribute")
}

async fn establish_bob_subscribes_to_alice(
    alice: &mut WsXmppClient,
    bob: &mut WsXmppClient,
    alice_bare: &str,
    bob_bare: &str,
) {
    alice
        .send(r#"<iq xmlns="jabber:client" type="get" id="roster-init-a"><query xmlns="jabber:iq:roster"/></iq>"#)
        .await
        .expect("alice roster get");
    let _ = alice
        .recv_matching(|frame| frame.contains("roster-init-a"))
        .await
        .expect("alice roster result");
    bob.send(r#"<iq xmlns="jabber:client" type="get" id="roster-init-b"><query xmlns="jabber:iq:roster"/></iq>"#)
        .await
        .expect("bob roster get");
    let _ = bob
        .recv_matching(|frame| frame.contains("roster-init-b"))
        .await
        .expect("bob roster result");

    alice
        .send(r#"<presence xmlns="jabber:client"/>"#)
        .await
        .expect("alice presence");
    bob.send(&format!(
        r#"<presence xmlns="jabber:client" type="subscribe" to="{alice_bare}"/>"#
    ))
    .await
    .expect("bob subscribes");
    let _ = alice
        .recv_matching(|frame| frame.contains(r#"type='subscribe'"#))
        .await
        .expect("alice receives subscribe");
    alice
        .send(&format!(
            r#"<presence xmlns="jabber:client" type="subscribed" to="{bob_bare}"/>"#
        ))
        .await
        .expect("alice approves");
    let _ = bob
        .recv_matching(|frame| frame.contains(r#"type='subscribed'"#))
        .await
        .expect("bob receives approval");
}

#[tokio::test]
async fn avatar_metadata_publish_fans_to_roster_contact_with_notify_caps() {
    let _serial = TEST_SERIAL.lock().await;
    let alice_password = format!("alice-{}", uuid::Uuid::new_v4());
    let bob_password = format!("bob-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[
        ("alice", alice_password.as_str()),
        ("bob", bob_password.as_str()),
    ]);
    let mut alice = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "alice",
        &alice_password,
        "avatar-caps-alice",
    )
    .await
    .expect("alice connect");
    let mut bob = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "bob",
        &bob_password,
        "avatar-caps-bob",
    )
    .await
    .expect("bob connect");
    let alice_bare = format!("alice@{DOMAIN}");
    let bob_bare = format!("bob@{DOMAIN}");
    let bob_full = bob.full_jid.clone().expect("bob full JID");

    establish_bob_subscribes_to_alice(&mut alice, &mut bob, &alice_bare, &bob_bare).await;

    let features = [NS_DISCO_INFO, AVATAR_METADATA_NOTIFY];
    let caps_node = "https://bob.example/avatar-metadata";
    let ver = caps_verification_string(&features);
    bob.send(&format!(
        r#"<presence xmlns="jabber:client"><c xmlns="{NS_CAPS}" hash="sha-1" node="{caps_node}" ver="{ver}"/></presence>"#
    ))
    .await
    .expect("bob advertises avatar notify caps");
    let disco_query = bob
        .recv_matching(|frame| {
            frame.contains("<iq")
                && frame.contains(r#"type='get'"#)
                && frame.contains(NS_DISCO_INFO)
        })
        .await
        .expect("server queries bob caps");
    let iq_id = extract_iq_id(&disco_query);
    bob.send(&format!(
        r#"<iq xmlns="jabber:client" type="result" id="{iq_id}" from="{bob_full}"><query xmlns="{NS_DISCO_INFO}" node="{caps_node}#{ver}"><identity category="client" type="pc" name="Bob's Client"/><feature var="{NS_DISCO_INFO}"/><feature var="{AVATAR_METADATA_NOTIFY}"/></query></iq>"#
    ))
    .await
    .expect("bob answers caps disco#info");
    bob.send(r#"<iq xmlns="jabber:client" type="get" id="avatar-caps-anchor"><ping xmlns="urn:xmpp:ping"/></iq>"#)
        .await
        .expect("send caps anchor ping");
    let _ = bob
        .recv_matching(|frame| frame.contains("avatar-caps-anchor") && frame.contains("<iq"))
        .await
        .expect("caps anchor ping result");

    let (_mock, avatar_url) = serve_png(tiny_png()).await;
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&alice_bare).set_photo_url(avatar_url),
    )
    .await;
    let sha1 = resp.photo_sha1_hex.expect("OIDC avatar published");
    let event = wait_for_event_message(&mut bob, NS_AVATAR_METADATA, Duration::from_secs(2))
        .await
        .expect("roster contact advertising avatar metadata +notify MUST receive the event");
    assert!(
        event.contains(&format!(r#"from='{alice_bare}'"#)),
        "PEP event MUST come from the owner bare JID: {event}"
    );
    assert!(
        event.contains(&format!(r#"id='{sha1}'"#)),
        "avatar metadata event MUST carry the published item: {event}"
    );

    let _ = bob.close().await;
    let _ = alice.close().await;
}

// ============================================================================
// The identity provider owns the picture
// ============================================================================
//
// Clients cannot write the XEP-0084 avatar nodes on their own PEP
// service: every publish, retract, purge and delete is refused with
// `<not-allowed/>`, and the OIDC sync stays the only writer.

/// Serve `bytes` as `image/png` from a fresh mock server; returns
/// the server (keep it alive) and the URL.
async fn serve_png(bytes: Vec<u8>) -> (wiremock::MockServer, String) {
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "image/png")
                .set_body_bytes(bytes),
        )
        .mount(&mock)
        .await;
    let url = format!("{}/avatar.png", mock.uri());
    (mock, url)
}

fn assert_not_allowed_picture(resp: &str, what: &str) {
    assert!(
        resp.contains(r#"type='error'"#) && resp.contains("<not-allowed"),
        "{what} MUST be refused with <not-allowed/>: {resp}"
    );
    assert!(
        resp.contains("Your profile picture comes from your sign-in provider"),
        "{what} refusal MUST explain that the picture is provider owned: {resp}"
    );
}

#[tokio::test]
async fn client_avatar_writes_on_own_pep_service_are_refused() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "avatar-refused").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    use base64::engine::general_purpose::STANDARD as BASE64;
    use base64::Engine as _;
    let png = tiny_png();
    let png_b64 = BASE64.encode(&png);
    let data = iq_set_to(
        &mut admin,
        "refused-data",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><publish node="{NS_AVATAR_DATA}"><item id="self-1"><data xmlns="{NS_AVATAR_DATA}">{png_b64}</data></item></publish></pubsub>"#
        ),
    )
    .await;
    assert_not_allowed_picture(&data, "avatar data publish");

    // The same publish without a `to` (implicit own PEP service).
    admin
        .send(&format!(
            r#"<iq type="set" id="refused-meta"><pubsub xmlns="{NS_PUBSUB}"><publish node="{NS_AVATAR_METADATA}"><item id="self-1"><metadata xmlns="{NS_AVATAR_METADATA}"><info id="self-1" type="image/png" bytes="{}"/></metadata></item></publish></pubsub></iq>"#,
            png.len()
        ))
        .await
        .expect("send metadata publish");
    let meta = admin
        .recv_matching(|frame| frame.contains("id='refused-meta'") && frame.contains("<iq"))
        .await
        .expect("metadata publish response");
    assert_not_allowed_picture(&meta, "avatar metadata publish");

    // The XEP-0084 §4.3 "disable" shape is refused too.
    let disable = iq_set_to(
        &mut admin,
        "refused-disable",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><publish node="{NS_AVATAR_METADATA}"><item id="current"><metadata xmlns="{NS_AVATAR_METADATA}"/></item></publish></pubsub>"#
        ),
    )
    .await;
    assert_not_allowed_picture(&disable, "empty metadata publish");

    // Removing the provider's picture is refused on every path.
    let (_mock, avatar_url) = serve_png(png.clone()).await;
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(avatar_url),
    )
    .await;
    let sha1 = resp.photo_sha1_hex.expect("OIDC avatar published");
    let retract = iq_set_to(
        &mut admin,
        "refused-retract",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><retract node="{NS_AVATAR_METADATA}"><item id="{sha1}"/></retract></pubsub>"#
        ),
    )
    .await;
    assert_not_allowed_picture(&retract, "avatar metadata retract");
    for (verb, node) in [("purge", NS_AVATAR_DATA), ("delete", NS_AVATAR_METADATA)] {
        let resp = iq_set_to(
            &mut admin,
            &format!("refused-{verb}"),
            &admin_bare,
            &format!(
                r#"<pubsub xmlns="http://jabber.org/protocol/pubsub#owner"><{verb} node="{node}"/></pubsub>"#
            ),
        )
        .await;
        assert_not_allowed_picture(&resp, &format!("avatar node {verb}"));
    }

    // The provider's picture is untouched.
    let metadata = iq_get_to(
        &mut admin,
        "refused-read",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{NS_AVATAR_METADATA}"/></pubsub>"#),
    )
    .await;
    assert!(
        metadata.contains(&format!(r#"id='{sha1}'"#)) && !metadata.contains("self-1"),
        "only the OIDC picture may be published: {metadata}"
    );

    let _ = admin.close().await;
}

// Another account cannot write someone's avatar nodes either; that was
// already `forbidden` and stays so.
#[tokio::test]
async fn other_accounts_still_cannot_write_an_avatar_node() {
    let _serial = TEST_SERIAL.lock().await;
    let bob_password = format!("ws-test-bob-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[("bob", bob_password.as_str())]);
    let admin_bare = format!("{ADMIN}@{DOMAIN}");
    let (_mock, avatar_url) = serve_png(tiny_png()).await;
    invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(avatar_url),
    )
    .await;
    let mut bob = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "bob",
        &bob_password,
        "foreign-avatar-bob",
    )
    .await
    .expect("bob connect");
    let resp = iq_set_to(
        &mut bob,
        "foreign-avatar",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><publish node="{NS_AVATAR_METADATA}"><item id="x"><metadata xmlns="{NS_AVATAR_METADATA}"/></item></publish></pubsub>"#
        ),
    )
    .await;
    assert!(
        resp.contains(r#"type='error'"#) && resp.contains("<forbidden"),
        "a foreign avatar publish stays forbidden: {resp}"
    );
    let _ = bob.close().await;
}

async fn assert_peer_reads_avatar(peer: &mut WsXmppClient, owner_bare: &str, item_id: &str) {
    for node in [NS_AVATAR_METADATA, NS_AVATAR_DATA] {
        let resp = iq_get_to(
            peer,
            &format!("peer-read-{item_id}-{node}"),
            owner_bare,
            &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{node}"/></pubsub>"#),
        )
        .await;
        assert!(
            resp.contains(r#"type='result'"#) && resp.contains(&format!(r#"id='{item_id}'"#)),
            "peer MUST be able to read {node} of the published avatar: {resp}"
        );
    }
}

#[tokio::test]
async fn oidc_published_avatar_is_readable_by_other_users() {
    let _serial = TEST_SERIAL.lock().await;
    let bob_password = format!("ws-test-bob-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[("bob", bob_password.as_str())]);
    let admin_bare = format!("{ADMIN}@{DOMAIN}");
    let (_mock, avatar_url) = serve_png(tiny_png()).await;
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_photo_url(avatar_url),
    )
    .await;
    let sha1 = resp.photo_sha1_hex.expect("OIDC avatar published");

    let mut bob = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "bob",
        &bob_password,
        "oidc-avatar-bob",
    )
    .await
    .expect("bob connect");
    assert_peer_reads_avatar(&mut bob, &admin_bare, &sha1).await;

    let _ = bob.close().await;
}

// An owner's explicit configure (`presence` or `roster`) is a privacy
// choice: the next OIDC avatar publish MUST NOT reopen it. Legacy Presence
// nodes are repaired once by the pubsub data fixup (storage tests).
#[tokio::test]
async fn republish_keeps_owner_configured_avatar_access_model() {
    let _serial = TEST_SERIAL.lock().await;
    let bob_password = format!("ws-test-bob-{}", uuid::Uuid::new_v4());
    let server = TestServer::start_with_extra_accounts(&[("bob", bob_password.as_str())]);
    let mut admin = admin_client(&server, "owner-choice-admin").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");
    let mut bob = WsXmppClient::connect_and_auth(
        &server.ws_url(),
        DOMAIN,
        "bob",
        &bob_password,
        "owner-choice-bob",
    )
    .await
    .expect("bob connect");

    let (_mock, avatar_url) = serve_png(tiny_png()).await;
    for access_model in ["presence", "roster"] {
        invoke_profile_publish(
            &server,
            &PublishReq::for_jid(&admin_bare).set_photo_url(avatar_url.clone()),
        )
        .await;
        for node in [NS_AVATAR_DATA, NS_AVATAR_METADATA] {
            let resp = iq_set_to(
                &mut admin,
                &format!("owner-choice-configure-{access_model}-{node}"),
                &admin_bare,
                &format!(
                    r#"<pubsub xmlns="http://jabber.org/protocol/pubsub#owner"><configure node="{node}"><x xmlns="jabber:x:data" type="submit"><field var="FORM_TYPE" type="hidden"><value>http://jabber.org/protocol/pubsub#node_config</value></field><field var="pubsub#access_model"><value>{access_model}</value></field></x></configure></pubsub>"#
                ),
            )
            .await;
            assert!(
                resp.contains(r#"type='result'"#),
                "configure {node}: {resp}"
            );
        }
        invoke_profile_publish(
            &server,
            &PublishReq::for_jid(&admin_bare).set_photo_url(avatar_url.clone()),
        )
        .await;

        for node in [NS_AVATAR_METADATA, NS_AVATAR_DATA] {
            let resp = iq_get_to(
                &mut bob,
                &format!("owner-choice-read-{access_model}-{node}"),
                &admin_bare,
                &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="{node}"/></pubsub>"#),
            )
            .await;
            // XEP-0060 items retrieval: presence and roster denials are
            // not-authorized with the model's pubsub#errors condition.
            let condition = if access_model == "presence" {
                "<presence-subscription-required"
            } else {
                "<not-in-roster-group"
            };
            assert!(
                resp.contains("type='error'")
                    && resp.contains("<not-authorized")
                    && resp.contains(condition),
                "non-roster peer MUST stay denied on a {access_model} {node}: {resp}"
            );
        }
    }

    let _ = bob.close().await;
    let _ = admin.close().await;
}

// ============================================================================
// Client vCard writes keep the provider's name and picture
// ============================================================================
//
// vcard-temp sets and vCard4 publishes replace the whole card. One that
// leaves out the name and picture keeps the ones the OIDC sync stored;
// one that changes them is refused; and the next OIDC sync still
// overwrites the name while keeping the client's own fields.

#[tokio::test]
async fn client_vcard_writes_keep_the_provider_name_and_picture() {
    let _serial = TEST_SERIAL.lock().await;
    let server = TestServer::start();
    let mut admin = admin_client(&server, "owned-vcards").await;
    let admin_bare = format!("{ADMIN}@{DOMAIN}");

    let (_mock, avatar_url) = serve_png(tiny_png()).await;
    let resp = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare)
            .set_photo_url(avatar_url)
            .set_name("Alice Provider"),
    )
    .await;
    let sha1 = resp.photo_sha1_hex.expect("OIDC avatar published");

    // vCard4 without fn / photo keeps the provider's.
    let publish = iq_set_to(
        &mut admin,
        "owned-v4-ok",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><publish node="urn:xmpp:vcard4"><item id="current"><vcard xmlns="{NS_VCARD4}"><nickname><text>ali</text></nickname></vcard></item></publish></pubsub>"#
        ),
    )
    .await;
    assert!(publish.contains(r#"type='result'"#), "{publish}");
    let vcard4 = iq_get_to(
        &mut admin,
        "owned-v4-read",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        vcard4.contains("Alice Provider")
            && vcard4.contains("ali")
            && vcard4.contains(&format!("item={sha1}")),
        "the stored card MUST keep the provider name and photo next to the nickname: {vcard4}"
    );

    // Changing either is refused.
    let refused = iq_set_to(
        &mut admin,
        "owned-v4-fn",
        &admin_bare,
        &format!(
            r#"<pubsub xmlns="{NS_PUBSUB}"><publish node="urn:xmpp:vcard4"><item id="current"><vcard xmlns="{NS_VCARD4}"><fn><text>Mallory</text></fn></vcard></item></publish></pubsub>"#
        ),
    )
    .await;
    assert!(
        refused.contains("<not-allowed")
            && refused.contains("Your display name comes from your sign-in provider"),
        "{refused}"
    );

    // vcard-temp: the same rules.
    let set = iq_set_to(
        &mut admin,
        "owned-temp-ok",
        &admin_bare,
        &format!(r#"<vCard xmlns="{NS_VCARD_TEMP}"><NICKNAME>ali</NICKNAME></vCard>"#),
    )
    .await;
    assert!(set.contains(r#"type='result'"#), "{set}");
    let temp = iq_get_to(
        &mut admin,
        "owned-temp-read",
        &admin_bare,
        &format!(r#"<vCard xmlns="{NS_VCARD_TEMP}"/>"#),
    )
    .await;
    assert!(
        temp.contains("Alice Provider") && temp.contains("<BINVAL") && temp.contains("ali"),
        "vcard-temp MUST keep the provider FN and PHOTO: {temp}"
    );
    let refused = iq_set_to(
        &mut admin,
        "owned-temp-photo",
        &admin_bare,
        &format!(
            r#"<vCard xmlns="{NS_VCARD_TEMP}"><PHOTO><EXTVAL>https://example.com/me.png</EXTVAL></PHOTO></vCard>"#
        ),
    )
    .await;
    assert!(
        refused.contains("<not-allowed")
            && refused.contains("Your profile picture comes from your sign-in provider"),
        "{refused}"
    );

    // The next OIDC sync still owns the name, and keeps the nickname.
    let resync = invoke_profile_publish(
        &server,
        &PublishReq::for_jid(&admin_bare).set_name("Alice Renamed"),
    )
    .await;
    assert!(
        resync.mirrored_vcard4 && resync.mirrored_vcard_temp,
        "{resync:?}"
    );
    let vcard4 = iq_get_to(
        &mut admin,
        "owned-v4-resync",
        &admin_bare,
        &format!(r#"<pubsub xmlns="{NS_PUBSUB}"><items node="urn:xmpp:vcard4"/></pubsub>"#),
    )
    .await;
    assert!(
        vcard4.contains("Alice Renamed")
            && !vcard4.contains("Alice Provider")
            && vcard4.contains("ali"),
        "{vcard4}"
    );

    let _ = admin.close().await;
}
