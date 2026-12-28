use super::*;

const BOB_VCARD: &str = include_str!("test_bob.vcf");
const BOB_FINGERPRINT: &str = "FD227D9F66EB37DFAADCA4D834BEF796E97E95D0";

fn settings() -> DeltaChatConfig {
    DeltaChatConfig {
        rpc_server: DEFAULT_RPC_SERVER.to_string(),
        account_qr_env: Some("PUSH_DC_QR".to_string()),
        addr: None,
        password_env: None,
        display_name: DEFAULT_DISPLAY_NAME.to_string(),
        allowed_fingerprints: vec![format_fingerprint(BOB_FINGERPRINT)],
        data_dir: None,
    }
}

fn allowed() -> HashSet<String> {
    settings().allowed_set()
}

fn inspected() -> Inspected {
    Inspected {
        msg_id: 42,
        chat_id: 12,
        sender_id: 10,
        is_single_chat: true,
        encrypted: true,
        fingerprint: Some(BOB_FINGERPRINT.to_string()),
        text: "hello".to_string(),
        kind: Kind::Text,
    }
}

#[test]
fn fingerprint_matches_delta_chat() {
    // The expected value is what Delta Chat 2.73 printed for this key.
    assert_eq!(
        fingerprint_from_vcard(BOB_VCARD).as_deref(),
        Some(BOB_FINGERPRINT)
    );
}

#[test]
fn address_contacts_have_no_fingerprint() {
    let vcard = "BEGIN:VCARD\r\nVERSION:4.0\r\nEMAIL:carol@example.org\r\nEND:VCARD\r\n";
    assert_eq!(fingerprint_from_vcard(vcard), None);
    let broken = "BEGIN:VCARD\r\nKEY:data:application/pgp-keys;base64\\,AAAA\r\nEND:VCARD\r\n";
    assert_eq!(fingerprint_from_vcard(broken), None);
}

#[test]
fn fingerprints_normalize_and_format() {
    let spaced = "fd22 7d9f 66eb 37df aadc  a4d8 34be f796 e97e 95d0";
    assert_eq!(normalize_fingerprint(spaced).unwrap(), BOB_FINGERPRINT);
    assert!(normalize_fingerprint("FD22").is_err());
    assert!(normalize_fingerprint(&"Z".repeat(40)).is_err());
    assert_eq!(
        format_fingerprint(BOB_FINGERPRINT),
        "FD22 7D9F 66EB 37DF AADC A4D8 34BE F796 E97E 95D0"
    );
}

#[test]
fn config_validation() {
    assert!(settings().validate().is_ok());
    assert!(settings().validate_enabled().is_ok());

    let mut both = settings();
    both.addr = Some("bot@example.org".to_string());
    both.password_env = Some("PW".to_string());
    assert!(both.validate().is_err());

    let mut login = settings();
    login.account_qr_env = None;
    login.addr = Some("bot@example.org".to_string());
    assert!(login.validate().is_err(), "addr needs password_env");
    login.password_env = Some("PW".to_string());
    assert!(login.validate().is_ok());

    let mut bad = settings();
    bad.allowed_fingerprints = vec!["nope".to_string()];
    assert!(bad.validate().is_err());

    let mut empty = settings();
    empty.allowed_fingerprints.clear();
    assert!(
        empty.validate().is_ok(),
        "pairing works before any key is allowed"
    );
    assert!(empty.validate_enabled().is_err());
}

#[test]
fn trust_check_requires_encryption_key_and_allowlist() {
    let allowed = allowed();
    assert_eq!(inspected().refusal(&allowed), None);

    let mut group = inspected();
    group.is_single_chat = false;
    assert_eq!(group.refusal(&allowed), Some("group_chat"));

    let mut plain = inspected();
    plain.encrypted = false;
    assert_eq!(plain.refusal(&allowed), Some("not_encrypted"));

    let mut keyless = inspected();
    keyless.fingerprint = None;
    assert_eq!(keyless.refusal(&allowed), Some("no_key"));

    let mut stranger = inspected();
    stranger.fingerprint = Some("A".repeat(40));
    assert_eq!(stranger.refusal(&allowed), Some("fingerprint_not_allowed"));
}

#[test]
fn raw_messages_use_the_fingerprint_as_handle() {
    let allowed = allowed();
    let raw = inspected().to_raw(&allowed);
    assert_eq!(raw.handle, BOB_FINGERPRINT);
    assert_eq!(raw.chat_identifier, "12");
    assert_eq!(raw.row_id, 42);
    assert!(raw.is_supported);
    assert_eq!(refusal_of(&raw, &allowed), None);

    let mut stranger = inspected();
    stranger.fingerprint = Some("A".repeat(40));
    let raw = stranger.to_raw(&allowed);
    assert!(!raw.is_supported);
    assert_eq!(refusal_of(&raw, &allowed), Some("fingerprint_not_allowed"));

    let mut plain = inspected();
    plain.encrypted = false;
    plain.fingerprint = None;
    let raw = plain.to_raw(&allowed);
    assert_eq!(refusal_of(&raw, &allowed), Some("not_encrypted_or_no_key"));
}

#[test]
fn messages_parse_from_rpc_json() {
    let text = json!({
        "id": 42, "chatId": 12, "fromId": 10, "text": "hi",
        "isInfo": false, "viewType": "Text"
    });
    let parsed = Inspected::from_message(&text).unwrap();
    assert_eq!(parsed.kind, Kind::Text);
    assert_eq!(parsed.text, "hi");
    // Trust facts are filled in later; a bare parse is never trusted.
    assert!(parsed.refusal(&allowed()).is_some());

    let image = json!({
        "id": 43, "chatId": 12, "fromId": 10, "text": "",
        "isInfo": false, "viewType": "Image",
        "file": "/x/blob.jpg", "fileMime": "image/jpeg", "fileBytes": 10
    });
    assert!(matches!(
        Inspected::from_message(&image).unwrap().kind,
        Kind::Image { .. }
    ));

    let voice = json!({
        "id": 44, "chatId": 12, "fromId": 10, "text": "",
        "isInfo": false, "viewType": "Voice", "file": "/x/v.ogg"
    });
    assert!(matches!(
        Inspected::from_message(&voice).unwrap().kind,
        Kind::Voice { .. }
    ));

    let info = json!({
        "id": 45, "chatId": 12, "fromId": 2, "text": "joined",
        "isInfo": true, "viewType": "Text"
    });
    assert_eq!(
        Inspected::from_message(&info).unwrap().kind,
        Kind::Unsupported
    );

    let sticker = json!({
        "id": 46, "chatId": 12, "fromId": 10, "text": "",
        "isInfo": false, "viewType": "Sticker", "file": "/x/s.webp"
    });
    assert_eq!(
        Inspected::from_message(&sticker).unwrap().kind,
        Kind::Unsupported
    );
}

#[test]
fn blobs_outside_the_data_dir_are_refused() {
    let dir = tempdir("blob");
    let inside = dir.join("a.jpg");
    std::fs::write(&inside, b"img").unwrap();
    assert_eq!(
        read_blob(&dir, inside.to_str().unwrap(), 10).unwrap(),
        b"img"
    );
    assert!(read_blob(&dir, inside.to_str().unwrap(), 2).is_err());
    let outside = tempdir("other").join("b.jpg");
    std::fs::write(&outside, b"img").unwrap();
    assert!(read_blob(&dir, outside.to_str().unwrap(), 10).is_err());
}

#[test]
fn rpc_responses_parse() {
    let ok = json!({"jsonrpc": "2.0", "id": 3, "result": 7});
    assert_eq!(rpc::parse_response(&ok), Some((3, Ok(json!(7)))));
    let err = json!({"jsonrpc": "2.0", "id": 4, "error": {"code": -1, "message": "boom"}});
    assert_eq!(
        rpc::parse_response(&err),
        Some((4, Err("boom".to_string())))
    );
    assert_eq!(rpc::parse_response(&json!({"method": "x"})), None);
}

fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("push-deltachat-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Runs against a real `deltachat-rpc-server` with offline accounts.
/// Set PUSH_TEST_DELTACHAT_RPC to the binary path to enable it.
#[tokio::test]
async fn real_rpc_server_fingerprints_and_chats() {
    let Ok(program) = std::env::var("PUSH_TEST_DELTACHAT_RPC") else {
        eprintln!("skipped: PUSH_TEST_DELTACHAT_RPC is not set");
        return;
    };
    let dir = tempdir("rpc");
    let rpc = Rpc::spawn(&program, &dir).unwrap();
    assert_eq!(existing_account(&rpc).await.unwrap(), None);
    let alice = rpc
        .call("add_account", json!([]))
        .await
        .unwrap()
        .as_u64()
        .unwrap();
    let bob = rpc
        .call("add_account", json!([]))
        .await
        .unwrap()
        .as_u64()
        .unwrap();
    for (account, addr) in [(alice, "alice@example.org"), (bob, "bob@example.org")] {
        rpc.call("add_pseudo_transport", json!([account, addr]))
            .await
            .unwrap();
    }
    assert_eq!(existing_account(&rpc).await.unwrap(), Some(alice));
    assert!(is_configured(&rpc, alice).await.unwrap());
    assert_eq!(self_addr(&rpc, alice).await.unwrap(), "alice@example.org");
    apply_bot_settings(&rpc, alice, &settings()).await.unwrap();

    let bob_card = rpc.call("make_vcard", json!([bob, [1]])).await.unwrap();
    let ids = rpc
        .call("import_vcard_contents", json!([alice, bob_card]))
        .await
        .unwrap();
    let bob_contact = ids[0].as_u64().unwrap();
    let fingerprint = contact_fingerprint(&rpc, alice, bob_contact)
        .await
        .unwrap()
        .expect("key-contact has a fingerprint");
    let info = rpc
        .call("get_contact_encryption_info", json!([alice, bob_contact]))
        .await
        .unwrap();
    assert!(
        info.as_str()
            .unwrap()
            .contains(&format_fingerprint(&fingerprint)[..24]),
        "our fingerprint matches Delta Chat's: {info}"
    );

    let chat = rpc
        .call("create_chat_by_contact_id", json!([alice, bob_contact]))
        .await
        .unwrap()
        .as_u64()
        .unwrap();
    assert_eq!(
        chat_fingerprint(&rpc, alice, chat).await.unwrap(),
        Some(fingerprint)
    );

    let carol = rpc
        .call(
            "create_contact",
            json!([alice, "carol@example.org", "Carol"]),
        )
        .await
        .unwrap()
        .as_u64()
        .unwrap();
    assert_eq!(contact_fingerprint(&rpc, alice, carol).await.unwrap(), None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rpc_server_version_minimum() {
    assert!(check_rpc_server_version("2.73.0").is_ok());
    assert!(check_rpc_server_version("v2.80.1").is_ok());
    assert!(check_rpc_server_version("deltachat-rpc-server 3.0.0").is_ok());
    let old = check_rpc_server_version("2.69.0").unwrap_err().to_string();
    assert!(old.contains("too old"), "{old}");
    assert!(check_rpc_server_version("garbage").is_err());
}
