//! Delegated request auth. The proposer signs a `BuilderRequestAuth` whose `data` is a delegate BLS
//! pubkey. The delegate then signs one auth per relay, for the same slot, whose `data` is
//! `<accepted auth data>?delegate=0x<delegate pubkey>&signature=0x<proposer's signature>`. The
//! relay rebuilds the proposer's auth from the delegate pubkey and the slot, so one proposer
//! signature per slot authenticates a sidecar's requests to every relay, while each delegated auth
//! is good at the one relay it names.

use alloy_primitives::{B256, hex};
use helix_common::api::REQUEST_AUTH_DELEGATE;
use helix_types::{BuilderRequestAuth, G1Point, SigError, SignedBuilderRequestAuth, gloas};

use super::error::ProposerApiError;

/// Verifies `auth`, delegated or plain, and returns whether it was delegated. The caller has
/// checked its slot.
pub(super) fn verify_request_auth(
    auth: &SignedBuilderRequestAuth,
    accepted_data: &[String],
    domain: B256,
    proposer_key: impl FnOnce() -> Result<G1Point, SigError>,
) -> Result<bool, ProposerApiError> {
    let data = &auth.message.data[..];
    let delegate_at = data
        .windows(REQUEST_AUTH_DELEGATE.len())
        .position(|window| window == REQUEST_AUTH_DELEGATE.as_bytes());
    let Some(at) = delegate_at else {
        if !accepted_data.is_empty() &&
            !accepted_data.iter().any(|accepted| accepted.as_bytes() == data)
        {
            return Err(ProposerApiError::RequestAuthDataMismatch);
        }
        proposer_key()
            .and_then(|key| auth.verify_signature(&key, domain))
            .map_err(|_| ProposerApiError::InvalidRequestAuthSignature)?;
        return Ok(false);
    };

    if accepted_data.is_empty() {
        return Err(ProposerApiError::InvalidDelegatedRequestAuth(
            "delegated auths are not accepted by this builder",
        ));
    }
    if !accepted_data.iter().any(|accepted| accepted.as_bytes() == &data[..at]) {
        return Err(ProposerApiError::RequestAuthDataMismatch);
    }
    // Lowercase only, so a delegation has one spelling at every relay
    let lowercase = |hex: &[u8]| hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    let (delegate, signature) = data[at + REQUEST_AUTH_DELEGATE.len()..]
        .strip_prefix(b"0x")
        .and_then(|params| params.split_at_checked(2 * 48))
        .and_then(|(delegate, params)| Some((delegate, params.strip_prefix(b"&signature=0x")?)))
        .filter(|(delegate, signature)| lowercase(delegate) && lowercase(signature))
        .and_then(|(delegate, signature)| {
            Some((
                hex::decode_to_array::<_, 48>(delegate).ok()?,
                hex::decode_to_array::<_, 96>(signature).ok()?,
            ))
        })
        .ok_or(ProposerApiError::InvalidDelegatedRequestAuth(
            "not ?delegate=0x<pubkey>&signature=0x<signature> in lowercase hex",
        ))?;
    let delegate_key = gloas::decode_pubkey(&delegate).map_err(|_| {
        ProposerApiError::InvalidDelegatedRequestAuth("delegate pubkey is not a valid key")
    })?;

    // The slot is the delegated auth's, so the proposer's signature must be for that slot
    proposer_key()
        .and_then(|key| {
            BuilderRequestAuth::verify(&delegate, auth.message.slot, &signature, &key, domain)
        })
        .map_err(|_| ProposerApiError::InvalidRequestAuthSignature)?;
    auth.verify_signature(&delegate_key, domain)
        .map_err(|_| ProposerApiError::InvalidDelegatedRequestAuthSignature)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use helix_types::{BlsPublicKeyBytes, BlsSecretKey, ChainSpec, RequestAuthData};
    use tree_hash::TreeHash;

    use super::*;

    // The vector Commit-Boost asserts too: both sides must sign and encode these bytes exactly.
    const PROPOSER_SECRET: [u8; 32] = [0x11; 32];
    const DELEGATE_SECRET: [u8; 32] = [0x22; 32];
    const SLOT: u64 = 1_234_567;
    const EXPECTED_DATA: &str = "relay.example.com";
    const PROPOSER_PUBKEY: &str = "0x97248533cef0908a5ebe52c3b487471301bf6369010e6167f63dd74feddac2dfb5336a59a331d38eb0e454d6f6fcb1a4";
    const DELEGATE_PUBKEY: &str = "0x8b5602ce59fb113eec6a6d917909b45e10560e69a4caa384d9006ab4fa1616c4883f89b4c731fcc932fac1b3b8bf82d6";
    const VALIDATOR_AUTH_SIGNATURE: &str = "0xa1866014d14eadbaacbf0644ae71b6563a17226edd2932874ea36e8883b32973c49e377d40534949bd56c08a8877d53604e5aa0682bba00c64297a03de0616be7b798989c57e52d822b05167aee15ab53a4070a5a732367a596ce7409759d6fa";
    /// The delegated auth's ssz, as hex
    const DELEGATED_AUTH: &str = "640000008ea4199facf03095fd750a7979d20e48e51c42d217c89b4a2e452b49303856d62cfa7d1561fbb752551ac3d782d34a510edefab27725f2c2d08679a2f4def459eb5e0e14046c92e55347497166cb05af987138d57ed372ea5b4393345cece9160c00000087d612000000000072656c61792e6578616d706c652e636f6d3f64656c65676174653d3078386235363032636535396662313133656563366136643931373930396234356531303536306536396134636161333834643930303661623466613136313663343838336638396234633733316663633933326661633162336238626638326436267369676e61747572653d3078613138363630313464313465616462616163626630363434616537316236353633613137323236656464323933323837346561333665383838336233323937336334396533373764343035333439343962643536633038613838373764353336303465356161303638326262613030633634323937613033646530363136626537623739383938396335376535326438323262303531363761656531356162353361343037306135613733323336376135393663653734303937353964366661";

    /// `ChainInfo::request_auth_domain` on Hoodi
    fn hoodi_domain() -> B256 {
        let mut spec = ChainSpec::mainnet();
        spec.genesis_fork_version = hex!("10000910");
        spec.get_request_auth_domain()
    }

    fn sign(secret: &[u8; 32], data: &[u8], slot: u64) -> SignedBuilderRequestAuth {
        let message = BuilderRequestAuth { data: RequestAuthData(data.to_vec().into()), slot };
        let root = gloas::signing_root(message.tree_hash_root(), hoodi_domain());
        let signature = BlsSecretKey::deserialize(secret).unwrap().sign(root);
        SignedBuilderRequestAuth { message, signature: signature.serialize().into() }
    }

    fn pubkey(secret: &[u8; 32]) -> BlsPublicKeyBytes {
        BlsSecretKey::deserialize(secret).unwrap().public_key().serialize().into()
    }

    /// The proposer's auth naming the delegate, and the delegate's auth carrying it for `target`
    fn delegated(target: &str, slot: u64) -> (SignedBuilderRequestAuth, SignedBuilderRequestAuth) {
        let proposer_auth = sign(&PROPOSER_SECRET, pubkey(&DELEGATE_SECRET).as_slice(), slot);
        let data = format!(
            "{target}?delegate={}&signature={}",
            pubkey(&DELEGATE_SECRET),
            proposer_auth.signature
        );
        (proposer_auth, sign(&DELEGATE_SECRET, data.as_bytes(), slot))
    }

    fn verify_with(
        auth: &SignedBuilderRequestAuth,
        accepted: &[&str],
    ) -> Result<bool, ProposerApiError> {
        let accepted: Vec<String> = accepted.iter().map(|data| data.to_string()).collect();
        let proposer_key = || gloas::decode_pubkey(pubkey(&PROPOSER_SECRET).as_slice());
        verify_request_auth(auth, &accepted, hoodi_domain(), proposer_key)
    }

    fn verify(auth: &SignedBuilderRequestAuth) -> Result<bool, ProposerApiError> {
        verify_with(auth, &[EXPECTED_DATA])
    }

    #[test]
    fn matches_the_vector_shared_with_commit_boost() {
        let (proposer_auth, auth) = delegated(EXPECTED_DATA, SLOT);
        assert_eq!(pubkey(&PROPOSER_SECRET).to_string(), PROPOSER_PUBKEY);
        assert_eq!(pubkey(&DELEGATE_SECRET).to_string(), DELEGATE_PUBKEY);
        assert_eq!(proposer_auth.signature.to_string(), VALIDATOR_AUTH_SIGNATURE);
        assert_eq!(hex::encode(ssz::Encode::as_ssz_bytes(&auth)), DELEGATED_AUTH);
        assert!(verify(&auth).unwrap());
    }

    #[test]
    fn any_accepted_data_can_be_the_target() {
        let (_, auth) = delegated("relay-b.example.com", SLOT);
        assert!(verify_with(&auth, &[EXPECTED_DATA, "relay-b.example.com"]).unwrap());
    }

    /// Each auth here is a valid delegated one with one thing changed, which the case names
    #[test]
    fn refuses_a_malformed_or_wrongly_signed_delegation() {
        let (proposer_auth, valid) = delegated(EXPECTED_DATA, SLOT);
        let data = String::from_utf8(valid.message.data.to_vec()).unwrap();
        let resigned = |data: String| sign(&DELEGATE_SECRET, data.as_bytes(), SLOT);
        let proposer_signature = proposer_auth.signature.to_string();
        let other_slot_signature = delegated(EXPECTED_DATA, SLOT + 1).0.signature.to_string();
        // A point that is not a valid key, which the proposer did sign
        let not_a_key = sign(&PROPOSER_SECRET, &[0u8; 48], SLOT).signature;
        let not_a_key =
            format!("{EXPECTED_DATA}?delegate=0x{}&signature={not_a_key}", "00".repeat(48));

        let malformed = || {
            ProposerApiError::InvalidDelegatedRequestAuth(
                "not ?delegate=0x<pubkey>&signature=0x<signature> in lowercase hex",
            )
        };
        let cases: [(&str, SignedBuilderRequestAuth, ProposerApiError); 14] = [
            (
                "a longer hostname",
                delegated("relay.example.com.evil", SLOT).1,
                ProposerApiError::RequestAuthDataMismatch,
            ),
            (
                "a shorter hostname",
                delegated("relay.example.co", SLOT).1,
                ProposerApiError::RequestAuthDataMismatch,
            ),
            ("uppercase hex", resigned(data.replacen("0x8b", "0x8B", 1)), malformed()),
            (
                "uppercase signature hex",
                resigned(data.replacen("0xa186", "0xA186", 1)),
                malformed(),
            ),
            ("no 0x", resigned(data.replacen("=0x", "=", 1)), malformed()),
            ("an uppercase 0X", resigned(data.replacen("=0x", "=0X", 1)), malformed()),
            (
                "an uppercase signature 0X",
                resigned(data.replacen("&signature=0x", "&signature=0X", 1)),
                malformed(),
            ),
            (
                "the hostname in another case",
                delegated("Relay.example.com", SLOT).1,
                ProposerApiError::RequestAuthDataMismatch,
            ),
            ("a renamed param", resigned(data.replacen("&signature=", "&sig=", 1)), malformed()),
            ("a param after", resigned(format!("{data}&ofac=true")), malformed()),
            ("a param between", resigned(data.replacen("&sig", "&ofac=true&sig", 1)), malformed()),
            (
                "not a key",
                resigned(not_a_key),
                ProposerApiError::InvalidDelegatedRequestAuth("delegate pubkey is not a valid key"),
            ),
            // The delegate signed it, but the proposer signed another slot
            (
                "the proposer's signature",
                resigned(data.replacen(&proposer_signature, &other_slot_signature, 1)),
                ProposerApiError::InvalidRequestAuthSignature,
            ),
            (
                "signed by the proposer",
                sign(&PROPOSER_SECRET, data.as_bytes(), SLOT),
                ProposerApiError::InvalidDelegatedRequestAuthSignature,
            ),
        ];
        for (name, auth, expected) in cases {
            let err = verify(&auth).expect_err(name);
            assert_eq!(err.to_string(), expected.to_string(), "{name}");
        }
    }

    #[test]
    fn only_a_relay_with_accepted_data_takes_delegation() {
        let (_, auth) = delegated(EXPECTED_DATA, SLOT);
        let refused = verify_with(&auth, &[]);
        let Err(ProposerApiError::InvalidDelegatedRequestAuth(reason)) = refused else {
            panic!("{refused:?}")
        };
        assert_eq!(reason, "delegated auths are not accepted by this builder");
    }

    /// Without `?delegate=` the plain check runs, which refuses the proposer's auth naming the
    /// delegate: anyone holding a delegated auth can rebuild it
    #[test]
    fn an_auth_without_a_delegation_takes_the_plain_check() {
        let (naming_the_delegate, _) = delegated(EXPECTED_DATA, SLOT);
        let naming_this_relay = sign(&PROPOSER_SECRET, EXPECTED_DATA.as_bytes(), SLOT);
        let signed_by_another_key = sign(&[0x33; 32], EXPECTED_DATA.as_bytes(), SLOT);
        assert!(matches!(verify(&naming_this_relay), Ok(false)));
        assert!(matches!(
            verify(&naming_the_delegate),
            Err(ProposerApiError::RequestAuthDataMismatch)
        ));
        assert!(matches!(
            verify(&signed_by_another_key),
            Err(ProposerApiError::InvalidRequestAuthSignature)
        ));
    }
}
