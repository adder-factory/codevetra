use secrecy::SecretString;
use std::assert_matches;
use std::{
    io::{Read as _, Write as _},
    net::TcpListener,
    thread,
};

use super::*;

#[test]
fn missing_credential_reports_only_the_validated_variable_name() {
    let root = tempfile::tempdir().unwrap_or_else(|error| panic!("fixture: {error}"));
    let variable = format!("CODEVETRA_JEV_MISSING_TEST_{}", std::process::id());
    assert!(std::env::var_os(&variable).is_none());
    let input = crate::ProjectLlmTierInput::jev(&variable)
        .unwrap_or_else(|error| panic!("valid tier: {error}"));
    crate::write_project_llm_tiers(root.path(), &[input])
        .unwrap_or_else(|error| panic!("write config: {error}"));
    let Err(error) = JevSettings::try_from_project(root.path()) else {
        panic!("missing key was accepted");
    };
    assert_eq!(
        serde_json::to_value(&error).unwrap_or_else(|error| panic!("error code: {error}")),
        "credential_missing"
    );
    assert_eq!(
        error.to_string(),
        format!("CodeVetra Jev environment variable {variable} is not set in this process")
    );
}

fn questions() -> BTreeMap<String, JevQuestion> {
    BTreeMap::from([
        (
            "action".to_owned(),
            JevQuestion::Choice {
                instructions: "Choose the next action.".to_owned(),
                criteria: BTreeMap::from([
                    ("read".to_owned(), "Inspect source".to_owned()),
                    ("stop".to_owned(), "Finish".to_owned()),
                ]),
            },
        ),
        (
            "sufficient".to_owned(),
            JevQuestion::Noul {
                instructions: "Is the available source sufficient?".to_owned(),
                criteria: None,
            },
        ),
    ])
}

fn valid_response() -> Value {
    serde_json::json!({"model":JEV_MODEL,"answers":{"action":{"type":"choice","choice":"read","probabilities":{"read":0.9,"stop":0.1},"confidence":0.8},"sufficient":{"type":"noul","noul":0.2}}})
}

#[test]
fn parallel_answer_validation_rejects_incomplete_or_foreign_decisions() {
    let q = questions();
    assert!(
        decode_response(
            &JevModel::preset(),
            &serde_json::to_vec(&valid_response()).unwrap_or_default(),
            &q
        )
        .is_ok()
    );
    let mut cases = Vec::new();
    let mut response = valid_response();
    response["answers"]["action"]["choice"] = "delete".into();
    cases.push(response);
    let mut response = valid_response();
    response["answers"]["action"]["confidence"] = 1.2.into();
    cases.push(response);
    let mut response = valid_response();
    response["answers"]["sufficient"]["noul"] = (-0.1).into();
    cases.push(response);
    let mut response = valid_response();
    response["answers"]["sufficient"] = serde_json::json!({"type":"choice","choice":"read","probabilities":{"read":1.0},"confidence":1.0});
    cases.push(response);
    let mut response = valid_response();
    response["answers"]["action"]["probabilities"]["stop"] = 0.95.into();
    cases.push(response);
    let mut response = valid_response();
    response["answers"]["extra"] = serde_json::json!({"type":"noul","noul":1.0});
    cases.push(response);
    let mut response = valid_response();
    response["answers"]
        .as_object_mut()
        .unwrap_or_else(|| panic!("fixture object"))
        .remove("sufficient");
    cases.push(response);
    for response in cases {
        assert_matches!(
            decode_response(
                &JevModel::preset(),
                &serde_json::to_vec(&response).unwrap_or_default(),
                &q
            ),
            Err(JevError::InvalidResponse)
        );
    }
    let duplicate = format!(
        r#"{{"model":"{JEV_MODEL}","answers":{{"action":{{"type":"choice","choice":"read","probabilities":{{"read":0.9,"read":0.9,"stop":0.1}},"confidence":0.8}},"sufficient":{{"type":"noul","noul":0.2}}}}}}"#
    );
    assert_matches!(
        decode_response(&JevModel::preset(), duplicate.as_bytes(), &q),
        Err(JevError::InvalidResponse)
    );
    let duplicate = format!(
        r#"{{"model":"{JEV_MODEL}","answers":{{"sufficient":{{"type":"noul","noul":0.2}},"sufficient":{{"type":"noul","noul":0.8}}}}}}"#
    );
    assert_matches!(
        decode_response(&JevModel::preset(), duplicate.as_bytes(), &q),
        Err(JevError::InvalidResponse)
    );
}

#[test]
fn request_bounds_apply_before_transport() {
    assert_matches!(
        encode_request(&JevModel::preset(), &Value::Null, &BTreeMap::new()),
        Err(JevError::RequestLimit)
    );
    assert_matches!(
        encode_request(
            &JevModel::preset(),
            &Value::String("s".repeat(MAXIMUM_STATE_BYTES)),
            &questions()
        ),
        Err(JevError::RequestLimit)
    );
    let q = BTreeMap::from([(
        "one".to_owned(),
        JevQuestion::Choice {
            instructions: "select".to_owned(),
            criteria: BTreeMap::from([("only".to_owned(), "only".to_owned())]),
        },
    )]);
    assert_matches!(
        encode_request(&JevModel::preset(), &Value::Null, &q),
        Err(JevError::RequestLimit)
    );
    let release = JevModel::parse("jev-1.17.2").unwrap_or_else(|e| panic!("release: {e}"));
    let body = encode_request(
        &release,
        &serde_json::json!({"task":"find code"}),
        &questions(),
    )
    .unwrap_or_else(|e| panic!("encode: {e}"));
    let value: Value = serde_json::from_slice(&body).unwrap_or_else(|e| panic!("JSON: {e}"));
    assert_eq!(
        value["questions"].as_object().map(serde_json::Map::len),
        Some(2)
    );
    assert_eq!(value["model"], "jev-1.17.2");
}

/// Serve `responses` to consecutive connections and return each raw request.
fn sequence_fixture(responses: Vec<String>) -> (Url, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("listen: {e}"));
    let address = listener
        .local_addr()
        .unwrap_or_else(|e| panic!("address: {e}"));
    let handle = thread::spawn(move || {
        responses
            .iter()
            .map(|response| {
                let (mut stream, _) = listener.accept().unwrap_or_else(|e| panic!("accept: {e}"));
                let request = read_request(&mut stream);
                let _ = stream.write_all(response.as_bytes());
                request
            })
            .collect()
    });
    let endpoint = Url::parse(&format!("http://{address}/v1/systemone"))
        .unwrap_or_else(|e| panic!("URL: {e}"));
    (endpoint, handle)
}

fn http_response(status: &str, body: &str, headers: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    )
}

/// Longest a scripted provider waits for the client's request.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes read from the client per socket read.
const REQUEST_CHUNK_BYTES: usize = 4096;
/// Blank line that ends HTTP request headers.
const HEADER_TERMINATOR: &str = "\r\n\r\n";

fn read_request(stream: &mut std::net::TcpStream) -> String {
    stream
        .set_read_timeout(Some(REQUEST_READ_TIMEOUT))
        .unwrap_or_else(|e| panic!("timeout: {e}"));
    let mut received = Vec::new();
    loop {
        let mut chunk = [0_u8; REQUEST_CHUNK_BYTES];
        let read = stream
            .read(&mut chunk)
            .unwrap_or_else(|e| panic!("read: {e}"));
        assert!(read > 0 && received.len() < MAXIMUM_REQUEST_BYTES);
        received.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&received);
        if let Some(end) = text.find(HEADER_TERMINATOR) {
            let length = text[..end]
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .and_then(|n| n.parse::<usize>().ok())
                })
                .unwrap_or_default();
            if received.len() >= end + HEADER_TERMINATOR.len() + length {
                break;
            }
        }
    }
    String::from_utf8(received).unwrap_or_else(|e| panic!("UTF-8: {e}"))
}

fn settings_for(endpoint: Url, credential: TierCredential) -> JevSettings {
    JevSettings {
        model: JevModel::preset(),
        endpoint,
        credential,
        timeout: Duration::from_secs(2),
        features: BTreeSet::from([JevFeature::Explore]),
        cache_scope: None,
    }
}

mod accounting;

fn fixture(status: &str, body: &str, headers: &str) -> (JevClient, thread::JoinHandle<String>) {
    let (endpoint, server) = sequence_fixture(vec![http_response(status, body, headers)]);
    let handle = thread::spawn(move || {
        server
            .join()
            .unwrap_or_else(|_| panic!("fixture server"))
            .remove(0)
    });
    let settings = settings_for(
        endpoint,
        TierCredential::Static(SecretString::from("private-fixture-key".to_owned())),
    );
    assert!(!format!("{settings:?}").contains("private-fixture"));
    (
        JevClient::new(settings).unwrap_or_else(|e| panic!("client: {e}")),
        handle,
    )
}

#[tokio::test]
async fn one_http_request_contains_all_parallel_questions_and_bearer_credential() {
    let (client, server) = fixture("200 OK", &valid_response().to_string(), "");
    let result = client
        .decide(&serde_json::json!({"task":"find code"}), &questions())
        .await
        .unwrap_or_else(|e| panic!("decision: {e}"));
    assert_eq!(result.answers.len(), 2);
    let request = server.join().unwrap_or_else(|_| panic!("fixture server"));
    assert!(request.starts_with("POST /v1/systemone HTTP/1.1\r\n"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer private-fixture-key")
    );
    let (_, body) = request
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("HTTP separator"));
    let body: Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("request JSON: {e}"));
    assert_eq!(
        body["questions"].as_object().map(serde_json::Map::len),
        Some(2)
    );
    assert!(!body.to_string().contains("private-fixture-key"));
}

#[test]
fn only_exact_release_names_parse_and_aliases_say_why() {
    for name in ["jev-0.0.0", "jev-1.16.0", "jev-10.200.3000"] {
        assert_eq!(
            JevModel::parse(name).map(|model| model.to_string()),
            Ok(name.to_owned())
        );
    }
    for alias in ["jev-latest", "jev-preview"] {
        assert_eq!(
            JevModel::parse(alias),
            Err(JevModelError::MovingAlias(alias))
        );
        assert_eq!(recognized_jev_model(alias), alias);
    }
    for name in [
        "",
        "jev-",
        "jev-1",
        "jev-1.16",
        "jev-1.16.0.1",
        "jev-1.16.0-rc1",
        "jev-1..0",
        "jev-+1.16.0",
        "jev-1.016.0",
        "jev-1.16.0 ",
        "JEV-1.16.0",
        "jev-latest-2",
        "jev-1.16.123456789012345678",
    ] {
        assert_eq!(
            JevModel::parse(name),
            Err(JevModelError::NotVersioned),
            "{name}"
        );
        assert_eq!(
            recognized_jev_model(name),
            "an unrecognized model name",
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_configured_release_is_requested_and_another_answer_is_a_mismatch() {
    let pinned = JevModel::parse("jev-1.17.2").unwrap_or_else(|e| panic!("release: {e}"));
    let answer = |model: &str| {
        let mut response = valid_response();
        response["model"] = model.into();
        http_response("200 OK", &response.to_string(), "")
    };
    let (endpoint, server) = sequence_fixture(vec![
        answer("jev-1.17.2"),
        answer(JEV_MODEL),
        // Shaped like a name and like a key: neither may be repeated.
        answer("<script>private-body</script>"),
        answer("sk-private-fixture-token"),
    ]);
    let mut settings = settings_for(
        endpoint,
        TierCredential::Static(SecretString::from("private-fixture-key".to_owned())),
    );
    settings.model = pinned.clone();
    let client = JevClient::new(settings).unwrap_or_else(|e| panic!("client: {e}"));
    let decided = client
        .decide(&Value::Null, &questions())
        .await
        .unwrap_or_else(|e| panic!("decision: {e}"));
    assert_eq!(decided.model, "jev-1.17.2");
    assert_eq!(
        client.decide(&Value::Null, &questions()).await.err(),
        Some(JevError::ModelMismatch {
            configured: pinned,
            answered: JEV_MODEL.to_owned(),
        })
    );
    for _ in 0..2 {
        let Err(unknown) = client.decide(&Value::Null, &questions()).await else {
            panic!("a foreign model was accepted");
        };
        let message = unknown.to_string();
        assert!(!message.contains("private"), "{message}");
        assert!(message.contains("an unrecognized model name"), "{message}");
        assert_eq!(
            serde_json::to_value(&unknown).unwrap_or_default(),
            "model_mismatch"
        );
    }
    for request in server.join().unwrap_or_else(|_| panic!("fixture server")) {
        assert!(request.contains(r#""model":"jev-1.17.2""#), "{request}");
    }
}

#[tokio::test]
async fn rejected_credentials_capacity_and_redirects_are_redacted() {
    for (status, expected) in [
        ("401 Unauthorized", JevError::AuthenticationFailed),
        ("429 Too Many Requests", JevError::RateLimited),
        ("529 Overloaded", JevError::RateLimited),
        ("422 Invalid", JevError::BackendRejected),
        ("503 Service Unavailable", JevError::EndpointUnavailable),
    ] {
        let (client, server) = fixture(status, "secret-provider-body", "");
        let result = client.decide(&Value::Null, &questions()).await;
        assert_matches!(&result, Err(error) if error == &expected);
        assert!(!format!("{result:?}").contains("secret-provider-body"));
        server.join().unwrap_or_else(|_| panic!("fixture server"));
    }
    let target =
        TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("redirect listener: {e}"));
    target
        .set_nonblocking(true)
        .unwrap_or_else(|e| panic!("nonblocking: {e}"));
    let address = target
        .local_addr()
        .unwrap_or_else(|e| panic!("redirect address: {e}"));
    let (client, server) = fixture(
        "302 Found",
        "",
        &format!("Location: http://{address}/must-not-receive-key\r\n"),
    );
    assert_matches!(
        client.decide(&Value::Null, &questions()).await,
        Err(JevError::BackendRejected)
    );
    assert_matches!(target.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
    server.join().unwrap_or_else(|_| panic!("fixture server"));
}

#[tokio::test]
async fn oversized_and_malformed_provider_bodies_cannot_control_retrieval() {
    for (body, expected) in [
        (
            "x".repeat(MAXIMUM_RESPONSE_BYTES + 1),
            JevError::ResponseLimit,
        ),
        ("not-json".to_owned(), JevError::InvalidResponse),
    ] {
        let (client, server) = fixture("200 OK", &body, "");
        assert_matches!(
            client.decide(&Value::Null, &questions()).await,
            Err(error) if error == expected
        );
        server.join().unwrap_or_else(|_| panic!("fixture server"));
    }
}

#[test]
fn decision_settings_reject_unreviewed_models_endpoints_and_excessive_deadlines() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("project: {e}"));
    std::fs::create_dir(root.path().join(".codevetra")).unwrap_or_else(|e| panic!("marker: {e}"));
    let valid = serde_json::json!({"version":2,"llm":{"enabled":true,"decisionLlm":{"provider":"typesafe","model":JEV_MODEL,"endpoint":JEV_ENDPOINT,"apiKey":"synthetic-fixture-key"}}});
    for (field, value) in [
        ("model", Value::from("latest")),
        (
            "endpoint",
            Value::from("https://untrusted.example/v1/systemone"),
        ),
        ("timeoutMs", Value::from(30001)),
    ] {
        let mut config = valid.clone();
        config["llm"]["decisionLlm"][field] = value;
        std::fs::write(
            root.path().join(".codevetra/config.json"),
            config.to_string(),
        )
        .unwrap_or_else(|e| panic!("config: {e}"));
        assert_matches!(
            JevSettings::try_from_project(root.path()),
            Err(JevError::ConfigurationUnavailable)
        );
    }
    std::fs::write(
        root.path().join(".codevetra/config.json"),
        valid.to_string(),
    )
    .unwrap_or_else(|e| panic!("config: {e}"));
    let settings = JevSettings::try_from_project(root.path())
        .unwrap_or_else(|e| panic!("settings: {e}"))
        .unwrap_or_else(|| panic!("missing tier"));
    assert_eq!(settings.timeout, DEFAULT_TIMEOUT);
    assert!(!format!("{settings:?}").contains("synthetic-fixture-key"));
}

/// A project whose decision tier pins `model` with a synthetic credential.
fn project_pinning(model: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("project: {e}"));
    std::fs::create_dir(root.path().join(".codevetra")).unwrap_or_else(|e| panic!("marker: {e}"));
    let config = serde_json::json!({"version":2,"llm":{"enabled":true,"decisionLlm":{
        "provider":"typesafe","model":model,"endpoint":JEV_ENDPOINT,"apiKey":"synthetic-fixture-key",
    }}});
    std::fs::write(
        root.path().join(".codevetra/config.json"),
        config.to_string(),
    )
    .unwrap_or_else(|e| panic!("config: {e}"));
    root
}

#[test]
fn any_versioned_release_is_usable_and_moving_aliases_are_not() {
    assert_eq!(JEV_MODEL, "jev-1.16.0");
    for release in ["jev-1.13.0", "jev-1.16.0", "jev-2.0.11"] {
        let root = project_pinning(release);
        let settings = JevSettings::try_from_project(root.path())
            .unwrap_or_else(|e| panic!("{release} settings: {e}"))
            .unwrap_or_else(|| panic!("{release} tier is missing"));
        assert!(format!("{settings:?}").contains(release));
    }
    for alias in [
        "jev-latest",
        "jev-preview",
        "jev-1.16",
        "jev-1.16.0-rc1",
        "jev-01.16.0",
    ] {
        let root = project_pinning(alias);
        assert_matches!(
            JevSettings::try_from_project(root.path()),
            Err(JevError::ConfigurationUnavailable),
            "{alias}"
        );
    }
}

#[test]
fn decision_config_is_opt_in_and_never_falls_back_to_chat() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("project: {e}"));
    std::fs::create_dir(root.path().join(".codevetra")).unwrap_or_else(|e| panic!("marker: {e}"));
    std::fs::write(root.path().join(".codevetra/config.json"), r#"{"version":2,"llm":{"enabled":true,"summarizeLlm":{"provider":"openai-compat","endpoint":"https://example.test","model":"chat"}}}"#).unwrap_or_else(|e| panic!("config: {e}"));
    assert!(
        JevSettings::try_from_project(root.path())
            .unwrap_or_else(|e| panic!("load: {e}"))
            .is_none()
    );
    let input = crate::ProjectLlmTierInput::jev("CODEVETRA_MISSING_JEV_FIXTURE_KEY")
        .unwrap_or_else(|e| panic!("input: {e}"));
    crate::write_project_llm_tiers(root.path(), &[input]).unwrap_or_else(|e| panic!("write: {e}"));
    assert_matches!(
        JevSettings::try_from_project(root.path()),
        Err(JevError::CredentialMissing { environment_variable })
            if environment_variable == "CODEVETRA_MISSING_JEV_FIXTURE_KEY"
    );
    let text = std::fs::read_to_string(root.path().join(".codevetra/config.json"))
        .unwrap_or_else(|e| panic!("read: {e}"));
    let config: Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("JSON: {e}"));
    assert_eq!(config["llm"]["decisionLlm"]["provider"], "typesafe");
    assert_eq!(
        config["llm"]["decisionLlm"]["apiKeyEnv"],
        "CODEVETRA_MISSING_JEV_FIXTURE_KEY"
    );
    assert!(config["llm"]["decisionLlm"].get("apiKey").is_none());
    assert_eq!(config["llm"]["summarizeLlm"]["model"], "chat");
}

#[tokio::test]
#[ignore = "requires an explicitly supplied TYPESAFE_AI_JEV_API_KEY for a real bounded provider request"]
async fn jev_live_parallel_decision() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("project: {e}"));
    std::fs::create_dir(root.path().join(".codevetra")).unwrap_or_else(|e| panic!("marker: {e}"));
    let input = crate::ProjectLlmTierInput::jev("TYPESAFE_AI_JEV_API_KEY")
        .unwrap_or_else(|e| panic!("input: {e}"));
    crate::write_project_llm_tiers(root.path(), &[input]).unwrap_or_else(|e| panic!("write: {e}"));
    let settings = JevSettings::try_from_project(root.path())
        .unwrap_or_else(|e| panic!("settings: {e}"))
        .unwrap_or_else(|| panic!("tier absent"));
    let client = JevClient::new(settings).unwrap_or_else(|e| panic!("client: {e}"));
    let result = client.decide(&serde_json::json!({"task":"Find the declaration of the parser. No source has been read."}), &questions()).await.unwrap_or_else(|e| panic!("live decision: {e}"));
    assert_eq!(result.model, JEV_MODEL);
    assert_matches!(
        result.answers.get("action"),
        Some(JevAnswer::Choice { choice, .. }) if choice == "read"
    );
    assert_matches!(
        result.answers.get("sufficient"),
        Some(JevAnswer::Noul { noul }) if *noul < 0.5
    );
}

#[test]
fn noul_criteria_serialize_with_api_names_and_share_criterion_bounds() {
    let criteria = |holds: String| {
        BTreeMap::from([(
            "relevant".to_owned(),
            JevQuestion::Noul {
                instructions: "Does the candidate implement the behavior?".to_owned(),
                criteria: Some(NoulCriteria {
                    holds,
                    fails: "Only shares vocabulary with the task.".to_owned(),
                }),
            },
        )])
    };
    let encoded = encode_request(
        &JevModel::preset(),
        &serde_json::json!({"task": "x"}),
        &criteria("Its body decides the behavior.".to_owned()),
    )
    .unwrap_or_else(|error| panic!("bounded criteria: {error}"));
    let request: Value =
        serde_json::from_slice(&encoded).unwrap_or_else(|error| panic!("request json: {error}"));
    assert_eq!(
        request["questions"]["relevant"]["criteria"],
        serde_json::json!({"true": "Its body decides the behavior.", "false": "Only shares vocabulary with the task."})
    );
    for invalid in [String::new(), "x".repeat(2049), "nul\0".to_owned()] {
        assert_eq!(
            encode_request(
                &JevModel::preset(),
                &serde_json::json!({"task": "x"}),
                &criteria(invalid)
            ),
            Err(JevError::RequestLimit)
        );
    }
    let without = BTreeMap::from([(
        "sufficient".to_owned(),
        JevQuestion::Noul {
            instructions: "Is it sufficient?".to_owned(),
            criteria: None,
        },
    )]);
    let encoded = encode_request(
        &JevModel::preset(),
        &serde_json::json!({"task": "x"}),
        &without,
    )
    .unwrap_or_else(|error| panic!("criteria-free noul: {error}"));
    let request: Value =
        serde_json::from_slice(&encoded).unwrap_or_else(|error| panic!("request json: {error}"));
    assert!(request["questions"]["sufficient"].get("criteria").is_none());
}

#[test]
fn decision_features_default_to_exploration_and_ignore_unknown_names() {
    let root = tempfile::tempdir().unwrap_or_else(|error| panic!("fixture: {error}"));
    let variable = format!("CODEVETRA_JEV_FEATURE_TEST_{}", std::process::id());
    let write = |features: Option<Vec<&str>>| {
        let mut input = crate::ProjectLlmTierInput::jev(&variable)
            .unwrap_or_else(|error| panic!("tier: {error}"));
        if let Some(features) = features {
            input = input
                .with_decision_features(features.into_iter().map(str::to_owned).collect())
                .unwrap_or_else(|error| panic!("features: {error}"));
        }
        crate::write_project_llm_tiers(root.path(), &[input])
            .unwrap_or_else(|error| panic!("write config: {error}"));
    };
    write(None);
    assert!(jev_feature_enabled(root.path(), JevFeature::Explore));
    assert!(!jev_feature_enabled(root.path(), JevFeature::Context));
    write(Some(vec!["context", "future_surface"]));
    assert!(!jev_feature_enabled(root.path(), JevFeature::Explore));
    assert!(jev_feature_enabled(root.path(), JevFeature::Context));
    write(Some(Vec::new()));
    assert!(!jev_feature_enabled(root.path(), JevFeature::Explore));
    assert!(!jev_feature_enabled(root.path(), JevFeature::Context));
    assert!(
        crate::ProjectLlmTierInput::jev(&variable)
            .and_then(|input| input.with_decision_features(vec!["Context".to_owned()]))
            .is_err(),
        "feature names are lowercase identifiers"
    );
}

/// Executable `/bin/sh` credential helper that counts its runs next to itself.
#[cfg(unix)]
fn credential_helper(root: &std::path::Path, name: &str, body: &str) -> crate::CredentialCommand {
    use std::os::unix::fs::PermissionsExt as _;

    let path = root.join(name);
    std::fs::write(
        &path,
        format!("#!/bin/sh\necho run >> \"$0.runs\"\n{body}\n"),
    )
    .unwrap_or_else(|e| panic!("helper: {e}"));
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|e| panic!("chmod: {e}"));
    crate::CredentialCommand::new(vec![
        path.to_str()
            .unwrap_or_else(|| panic!("helper path is not UTF-8"))
            .to_owned(),
    ])
    .unwrap_or_else(|e| panic!("command: {e}"))
}

#[cfg(unix)]
fn helper_runs(root: &std::path::Path, name: &str) -> usize {
    std::fs::read_to_string(root.join(format!("{name}.runs")))
        .map_or(0, |text| text.lines().count())
}

#[cfg(unix)]
#[tokio::test]
async fn command_credential_runs_on_first_use_and_once_more_after_a_rejection() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let name = "rotating-jev";
    let command = credential_helper(
        root.path(),
        name,
        "printf 'jev-key-%s\\n' \"$(wc -l < \"$0.runs\" | tr -d ' ')\"",
    );
    let (endpoint, server) = sequence_fixture(vec![
        http_response("401 Unauthorized", "", ""),
        http_response("200 OK", &valid_response().to_string(), ""),
    ]);
    let client = JevClient::new(settings_for(endpoint, TierCredential::Command(command)))
        .unwrap_or_else(|e| panic!("client: {e}"));
    assert_eq!(
        helper_runs(root.path(), name),
        0,
        "construction ran the helper"
    );
    let decision = client
        .decide(&serde_json::json!({"task":"find code"}), &questions())
        .await
        .unwrap_or_else(|e| panic!("decision: {e}"));
    assert_eq!(decision.answers.len(), 2);
    let requests = server.join().unwrap_or_else(|_| panic!("fixture server"));
    let authorization = |request: &String| {
        request
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .map(str::to_owned)
    };
    assert_eq!(
        requests.iter().map(authorization).collect::<Vec<_>>(),
        [
            Some("authorization: Bearer jev-key-1".to_owned()),
            Some("authorization: Bearer jev-key-2".to_owned())
        ]
    );
    assert_eq!(helper_runs(root.path(), name), 2);
    assert_eq!(
        decision.metrics.map(|metrics| metrics.provider_requests),
        Some(2)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failing_credential_command_falls_back_without_contacting_the_provider() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let name = "locked-jev";
    let command = credential_helper(
        root.path(),
        name,
        "printf 'leaked-secret'\nprintf 'stderr-secret' >&2\nexit 4",
    );
    let provider = TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| panic!("listen: {e}"));
    provider
        .set_nonblocking(true)
        .unwrap_or_else(|e| panic!("nonblocking: {e}"));
    let endpoint = Url::parse(&format!(
        "http://{}/v1/systemone",
        provider
            .local_addr()
            .unwrap_or_else(|e| panic!("address: {e}"))
    ))
    .unwrap_or_else(|e| panic!("URL: {e}"));
    let client = JevClient::new(settings_for(
        endpoint,
        TierCredential::Command(command.clone()),
    ))
    .unwrap_or_else(|e| panic!("client: {e}"));
    let Err(error) = client.decide(&Value::Null, &questions()).await else {
        panic!("a failed credential command produced a decision");
    };
    assert_eq!(
        serde_json::to_value(&error).unwrap_or_else(|e| panic!("error code: {e}")),
        "credential_unavailable"
    );
    assert_eq!(
        error.to_string(),
        format!("CodeVetra Jev credential command `{name}` exited with status 4")
    );
    assert!(!format!("{error:?}").contains("secret"));
    assert_matches!(provider.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);

    // While the failure is recent, settings report it without re-running the
    // helper, so exploration keeps its native path and reranker.
    std::fs::create_dir(root.path().join(".codevetra")).unwrap_or_else(|e| panic!("state: {e}"));
    std::fs::write(
        root.path().join(".codevetra/config.json"),
        serde_json::json!({"version":2,"llm":{"enabled":true,"decisionLlm":{
            "provider":"typesafe","model":JEV_MODEL,
            "apiKeyCommand":[command.program()]}}})
        .to_string(),
    )
    .unwrap_or_else(|e| panic!("config: {e}"));
    assert_matches!(
        JevSettings::try_from_project(root.path()),
        Err(JevError::CredentialUnavailable(_))
    );
    assert_eq!(helper_runs(root.path(), name), 1);
}

#[cfg(unix)]
#[test]
fn configured_command_is_not_run_when_settings_are_loaded() {
    let root = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
    let name = "unused-jev";
    let command = credential_helper(root.path(), name, "printf 'jev-key'");
    let input = crate::ProjectLlmTierInput::jev("TYPESAFE_API_KEY")
        .and_then(|input| input.with_api_key_command(command))
        .unwrap_or_else(|e| panic!("input: {e}"));
    crate::write_project_llm_tiers(root.path(), &[input]).unwrap_or_else(|e| panic!("write: {e}"));
    let settings = JevSettings::try_from_project(root.path())
        .unwrap_or_else(|e| panic!("settings: {e}"))
        .unwrap_or_else(|| panic!("missing tier"));
    assert!(settings.allows(JevFeature::Explore));
    assert!(!format!("{settings:?}").contains(name));
    assert_eq!(helper_runs(root.path(), name), 0);
}
