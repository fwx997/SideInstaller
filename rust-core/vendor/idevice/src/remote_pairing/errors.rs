// Jackson Coxson

/// Errors specific to remote pairing operations
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum RemotePairingError {
    #[error("Unknown TLV: {0}")]
    UnknownTlv(u8),
    #[error("Malformed TLV")]
    MalformedTlv,
    #[error("Pairing rejected: {0}")]
    PairingRejected(String),
    #[cfg(feature = "remote_pairing")]
    #[error("Base64 decode error")]
    Base64DecodeError(#[from] base64::DecodeError),
    #[error("Pair verify failed")]
    PairVerifyFailed,
    #[error("The device has not been unlocked recently. Unlock it and try again; the pairing file was kept.")]
    RecentUnlockRequired,
    #[error("SRP auth failed")]
    SrpAuthFailed,
    #[cfg(feature = "remote_pairing")]
    #[error("Chacha encryption error")]
    ChachaEncryption(chacha20poly1305::Error),
}

impl RemotePairingError {
    pub fn sub_code(&self) -> i32 {
        match self {
            Self::UnknownTlv(_) => 1,
            Self::MalformedTlv => 2,
            Self::PairingRejected(_) => 3,
            #[cfg(feature = "remote_pairing")]
            Self::Base64DecodeError(_) => 4,
            Self::PairVerifyFailed => 5,
            Self::SrpAuthFailed => 6,
            #[cfg(feature = "remote_pairing")]
            Self::ChachaEncryption(_) => 7,
            Self::RecentUnlockRequired => 8,
        }
    }
}

impl crate::IdeviceError {
    /// The device needs user presence, not another pairing identity.
    pub fn requires_recent_unlock(&self) -> bool {
        matches!(self, Self::RemotePairing(RemotePairingError::RecentUnlockRequired))
    }
}

/// Inspect only protocol error envelopes. Never stringify the response: it can
/// contain pairing keys, device identifiers or unrelated messages.
pub(crate) fn check_device_error(response: &plist::Value) -> Result<(), crate::IdeviceError> {
    if recent_unlock_in(response, 0) {
        return Err(RemotePairingError::RecentUnlockRequired.into());
    }
    Ok(())
}

fn recent_unlock_in(value: &plist::Value, depth: usize) -> bool {
    if depth > 8 { return false; }
    let Some(dictionary) = value.as_dictionary() else { return false; };
    let domain = dictionary.get("domain").and_then(plist::Value::as_string);
    let code = dictionary.get("code").and_then(plist::Value::as_signed_integer);
    let description = dictionary.get("NSLocalizedDescription").and_then(plist::Value::as_string)
        .or_else(|| dictionary.get("userInfo").and_then(plist::Value::as_dictionary)
            .and_then(|info| info.get("NSLocalizedDescription")).and_then(plist::Value::as_string));
    let remote_domain = domain == Some("com.apple.dt.RemotePairingError");
    let recent_description = description.is_some_and(|text|
        text.to_ascii_lowercase().contains("has not been unlocked recently"));
    if (remote_domain && code == Some(1016)) || ((domain.is_none() || remote_domain) && recent_description) {
        return true;
    }
    // An error in another domain must not inherit our 1016 meaning.
    if domain.is_some() && !remote_domain { return false; }
    ["response", "_1", "_0", "event", "createListener", "error", "errorExtended",
        "wrappedError", "pairingRejectedWithError", "NSUnderlyingError"].iter()
        .filter_map(|key| dictionary.get(*key))
        .any(|nested| recent_unlock_in(nested, depth + 1))
}
