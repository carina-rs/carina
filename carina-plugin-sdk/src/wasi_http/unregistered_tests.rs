use super::*;
use carina_core::provider::ProviderPlan;
use carina_provider_protocol::diagnostics::HttpDiagnostic;

thread_local! {
    static HTTP_EVENTS: std::cell::RefCell<Vec<HttpDiagnostic>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

pub(super) fn record_http_event(event: HttpDiagnostic) {
    HTTP_EVENTS.with_borrow_mut(|events| events.push(event));
}

fn take_http_events() -> Vec<HttpDiagnostic> {
    HTTP_EVENTS.with_borrow_mut(std::mem::take)
}

fn request(body: Vec<u8>) -> http::Request<Vec<u8>> {
    http::Request::builder()
        .method("POST")
        .uri("https://example.com/object?version=2")
        .header("x-request-id", "request-123")
        .header("x-api-key", "registered-secret")
        .body(body)
        .unwrap()
}

fn canned_response() -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(201)
        .header("x-response-id", "response-123")
        .body(b"response".to_vec())
        .unwrap()
}

fn assert_request_event(event: &HttpDiagnostic) {
    assert_eq!(event.method, "POST");
    assert_eq!(event.uri, "https://example.com/object?version=2");
    let mut headers = event.headers.clone();
    headers.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        headers,
        vec![
            ("x-api-key".into(), b"registered-secret".to_vec()),
            ("x-request-id".into(), b"request-123".to_vec()),
        ]
    );
    assert_eq!(event.request_body_bytes, 7);
    assert_eq!(event.phases_ms, [0; 7]);
}

#[test]
fn send_unregistered_emits_the_same_http_event_as_send_request() {
    let session = ProviderPlan::state_only().test_session("neutral", None, None);
    let diagnostics = crate::ProviderDiagnostics::from_session(&session);
    let secret = diagnostics
        .register_secret(crate::protected_material::SecretMaterial::new(
            "registered-secret".into(),
        ))
        .unwrap();
    for unregistered in [false, true] {
        let capture = NativeRequestCapture::start(Ok(canned_response()));
        let request = request(b"request".to_vec());
        let response = if unregistered {
            send_unregistered(&diagnostics, request, RequestTimeouts::default())
        } else {
            send_request(secret.authorize_header(request, "x-api-key").unwrap())
        }
        .unwrap();
        assert_eq!(response.status(), 201);
        assert_eq!(response.headers()["x-response-id"], "response-123");
        assert_eq!(response.body(), b"response");
        let requests = capture.finish();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].timeouts().as_nanos(), [None; 3]);

        let events = take_http_events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_request_event(event);
        assert_eq!(event.response_body_bytes, Some(8));
        assert_eq!(event.status, Some(201));
        assert!(event.transport_code.is_none());
    }
}

#[test]
fn send_unregistered_does_not_grow_guest_secret_inventory() {
    const REQUEST_COUNT: usize = 2000;
    let session = ProviderPlan::state_only().test_session("neutral", None, None);
    let diagnostics = crate::ProviderDiagnostics::from_session(&session);
    let inventory = session.guest_inventory();
    assert!(inventory.is_empty());

    let capture = NativeRequestCapture::start(Ok(canned_response()));
    for index in 0..REQUEST_COUNT {
        let request = http::Request::builder()
            .method("POST")
            .uri(format!(
                "https://example.com/object?request={index}&token=query-token-{index}"
            ))
            .header(
                http::header::AUTHORIZATION,
                format!("Signature request-signature-{index}"),
            )
            .header("x-api-key", format!("request-secret-{index}"))
            .body(Vec::new())
            .unwrap();
        let response =
            send_unregistered(&diagnostics, request, RequestTimeouts::default()).unwrap();
        assert_eq!(response.status(), 201);
    }
    assert_eq!(capture.finish().len(), REQUEST_COUNT);
    assert_eq!(take_http_events().len(), REQUEST_COUNT);
    assert!(inventory.is_empty());

    diagnostics
        .register_secret(crate::protected_material::SecretMaterial::new(
            "inventory-canary".into(),
        ))
        .unwrap();
    assert!(!inventory.is_empty());
}

#[test]
fn send_unregistered_emits_one_http_event_for_early_transport_failures() {
    let session = ProviderPlan::state_only().test_session("neutral", None, None);
    let diagnostics = crate::ProviderDiagnostics::from_session(&session);
    for failure in [
        TransportFailure::for_test(SendPhase::NotSent),
        TransportFailure::from_code("connection refused", ErrorCode::ConnectionRefused),
        TransportFailure::from_code("protocol error", ErrorCode::HttpProtocolError),
    ] {
        let phase = failure.phase();
        let expected_code = failure.code().map(trace_transport_code);
        let capture = NativeRequestCapture::start(Err(failure));
        let failure = send_unregistered(
            &diagnostics,
            request(b"request".to_vec()),
            RequestTimeouts::default(),
        )
        .unwrap_err();
        assert_eq!(failure.phase(), phase);
        assert_eq!(failure.code().map(trace_transport_code), expected_code);
        assert_eq!(capture.finish().len(), 1);
        let events = take_http_events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_request_event(event);
        assert_eq!(event.response_body_bytes, None);
        assert_eq!(event.status, None);
        assert_eq!(event.transport_code, expected_code);
    }
}

#[test]
fn send_unregistered_keeps_content_length_framing() {
    let session = ProviderPlan::state_only().test_session("neutral", None, None);
    let diagnostics = crate::ProviderDiagnostics::from_session(&session);
    for body in [Vec::new(), b"hello".to_vec(), vec![42; 8193]] {
        let capture = NativeRequestCapture::start(Ok(canned_response()));
        let timeouts = RequestTimeouts {
            connect: Some(Duration::from_secs(1)),
            first_byte: Some(Duration::from_millis(200)),
            between_bytes: Some(Duration::from_nanos(3)),
        };
        send_unregistered(&diagnostics, request(body.clone()), timeouts).unwrap();
        let requests = capture.finish();
        assert_eq!(requests.len(), 1);
        let captured = &requests[0];
        assert_eq!(captured.method(), "POST");
        assert_eq!(captured.uri(), "https://example.com/object?version=2");
        assert_eq!(captured.body(), body);
        let captured_timeouts = captured.timeouts();
        assert_eq!(captured_timeouts.connect, timeouts.connect);
        assert_eq!(captured_timeouts.first_byte, timeouts.first_byte);
        assert_eq!(captured_timeouts.between_bytes, timeouts.between_bytes);
        let lengths: Vec<_> = captured
            .headers()
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .collect();
        assert_eq!(lengths.len(), 1);
        assert_eq!(lengths[0].1, body.len().to_string().as_bytes());
        assert!(
            !captured
                .headers()
                .iter()
                .any(|(name, _)| name == "transfer-encoding")
        );
    }
}

#[test]
fn request_timeouts_default_to_none_and_convert_each_field_to_nanoseconds() {
    let timeouts = RequestTimeouts::default();
    assert!(timeouts.connect.is_none());
    assert!(timeouts.first_byte.is_none());
    assert!(timeouts.between_bytes.is_none());
    assert!(build_request_options(&timeouts).is_none());
    assert_eq!(timeouts.as_nanos(), [None; 3]);
    for (timeouts, expected) in [
        (
            RequestTimeouts {
                connect: Some(Duration::from_millis(123)),
                ..Default::default()
            },
            [Some(123_000_000), None, None],
        ),
        (
            RequestTimeouts {
                first_byte: Some(Duration::from_secs(2)),
                ..Default::default()
            },
            [None, Some(2_000_000_000), None],
        ),
        (
            RequestTimeouts {
                between_bytes: Some(Duration::from_nanos(7)),
                ..Default::default()
            },
            [None, None, Some(7)],
        ),
        (
            RequestTimeouts {
                connect: Some(Duration::ZERO),
                first_byte: Some(Duration::from_secs(1)),
                between_bytes: Some(Duration::from_nanos(u64::MAX)),
            },
            [Some(0), Some(1_000_000_000), Some(u64::MAX)],
        ),
        (
            RequestTimeouts {
                connect: Some(Duration::from_secs(u64::MAX)),
                first_byte: Some(Duration::from_secs(u64::MAX)),
                between_bytes: Some(Duration::from_secs(u64::MAX)),
            },
            [Some(u64::MAX); 3],
        ),
    ] {
        assert_eq!(timeouts.as_nanos(), expected);
    }
}

#[test]
fn transport_failure_for_test_preserves_send_phase() {
    for phase in [SendPhase::NotSent, SendPhase::MaybeSent] {
        let failure = TransportFailure::for_test(phase);
        assert_eq!(failure.phase(), phase);
        assert!(failure.code().is_none());
    }
}

#[test]
fn native_request_capture_is_scoped_to_its_thread_and_guard() {
    let request = WasiRequest {
        method: "GET".into(),
        uri: "https://example.com/".into(),
        headers: Vec::new(),
        body: RequestBody::Empty,
    };
    let timeouts = RequestTimeouts::default();
    assert!(capture_native_request(&request, &timeouts).is_none());
    {
        let _capture = NativeRequestCapture::start(Ok(canned_response()));
        assert!(capture_native_request(&request, &timeouts).unwrap().is_ok());
        std::thread::spawn(move || assert!(capture_native_request(&request, &timeouts).is_none()))
            .join()
            .unwrap();
    }
    let capture =
        NativeRequestCapture::start(Err(TransportFailure::for_test(SendPhase::MaybeSent)));
    let session = ProviderPlan::state_only().test_session("neutral", None, None);
    let diagnostics = crate::ProviderDiagnostics::from_session(&session);
    for _ in 0..2 {
        assert_eq!(
            send_unregistered(
                &diagnostics,
                http::Request::new(Vec::new()),
                RequestTimeouts::default()
            )
            .unwrap_err()
            .phase(),
            SendPhase::MaybeSent
        );
    }
    assert_eq!(capture.finish().len(), 2);
}
