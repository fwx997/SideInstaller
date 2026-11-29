use super::*;
use std::collections::VecDeque;
use std::pin::Pin;

#[derive(Debug, Default)]
struct DeviceReplies {
    replies: VecDeque<plist::Value>,
    sent: Vec<serde_json::Value>,
}

impl RpPairingSocketProvider for DeviceReplies {
    fn send_plain(&mut self, value: impl Serialize, _seq: usize)
        -> Pin<Box<dyn Future<Output = Result<(), IdeviceError>> + Send + '_>> {
        self.sent.push(serde_json::to_value(value).unwrap());
        Box::pin(async { Ok(()) })
    }

    fn send_encrypted(&mut self, _ciphertext: Vec<u8>, _seq: usize)
        -> Pin<Box<dyn Future<Output = Result<(), IdeviceError>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn recv_plain<'a>(&'a mut self)
        -> Pin<Box<dyn Future<Output = Result<plist::Value, IdeviceError>> + Send + 'a>> {
        let response = self.replies.pop_front().expect("no extra pairing request is allowed");
        Box::pin(async move { Ok(response) })
    }

    fn serialize_bytes(bytes: &[u8]) -> plist::Value { plist::Value::Data(bytes.to_vec()) }
    fn deserialize_bytes(value: plist::Value) -> Option<Vec<u8>> { value.into_data() }
}

fn unlock_error() -> plist::Value {
    plist!({"domain": "com.apple.dt.RemotePairingError", "code": 1016,
        "userInfo": {"NSLocalizedDescription": "The device has not been unlocked recently",
                     "private_key": "must-never-appear-in-the-error"}})
}

#[test]
fn exact_error_domain_or_explicit_unlock_description_is_required() {
    let matches = [
        plist!({"errorExtended": unlock_error()}),
        plist!({"error": {"domain": "com.apple.dt.RemotePairingError", "code": 1016,
                          "userInfo": {"NSLocalizedDescription": "Localized system message"}}}),
        plist!({"errorExtended": {"userInfo": {"NSLocalizedDescription": "The device has not been unlocked recently."}}}),
    ];
    for response in matches {
        let error = errors::check_device_error(&response).unwrap_err();
        assert!(error.requires_recent_unlock());
        assert_eq!((error.code(), error.sub_code()), (103, 8));
        assert!(!error.to_string().contains("must-never-appear"));
    }
    let unrelated = [
        plist!({"errorExtended": {"domain": "another.domain", "code": 1016}}),
        plist!({"errorExtended": {"domain": "another.domain", "code": 1016,
            "userInfo": {"NSLocalizedDescription": "The device has not been unlocked recently"}}}),
        plist!({"errorExtended": {"domain": "com.apple.dt.RemotePairingError", "code": 1017}}),
        plist!({"errorExtended": {"code": 1016}}),
        plist!({"unrelatedData": "The device has not been unlocked recently"}),
        plist!({"createListener": {"port": 1016}}),
        plist!({"createListener": {}}),
    ];
    for response in unrelated { assert!(errors::check_device_error(&response).is_ok()); }
}

#[tokio::test]
async fn encrypted_listener_response_preserves_the_unlock_cause() {
    let mut rpc = RemotePairingClient::new(DeviceReplies::default(), "test");
    let result = plist!({"response": {"_1": {"errorExtended": unlock_error()}}});
    let encoded = serde_json::to_vec(&result).unwrap();
    let nonce_bytes = [0u8; 12];
    let ciphertext = rpc.server_cipher.encrypt(Nonce::from_slice(&nonce_bytes), encoded.as_slice()).unwrap();
    rpc.inner.replies.push_back(plist!({"message": {"streamEncrypted": {
        "_0": plist::Value::Data(ciphertext)}}}));
    let error = rpc.create_tcp_listener().await.unwrap_err();
    assert!(error.requires_recent_unlock());
    assert!(rpc.inner.replies.is_empty());
}

#[tokio::test]
async fn denied_user_presence_never_regenerates_pairing_keys_or_requests_a_pin() {
    let replies = VecDeque::from([
        plist!({"response": {"_1": {"handshake": {"_0": {"deviceOptions": {}}}}}}),
        plist!({"event": {"_0": {"pairingRejectedWithError": {"wrappedError": unlock_error()}}}}),
    ]);
    let mut rpc = RemotePairingClient::new(DeviceReplies { replies, ..Default::default() }, "test");
    let mut pairing = RpPairingFile::generate("existing-host");
    let original = pairing.to_bytes();
    let result = rpc.connect(&mut pairing, || async { panic!("must not ask for a new PIN") }).await;
    assert!(result.unwrap_err().requires_recent_unlock());
    assert_eq!(pairing.to_bytes(), original);
    assert_eq!(rpc.inner.sent.len(), 2);
    assert!(!rpc.inner.sent.iter().any(|request| request.to_string().contains("setupManualPairing")));
}
