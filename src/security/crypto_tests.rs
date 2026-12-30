use super::*;
use base64::Engine;

fn sample_key() -> String {
    // 32 bytes key (all 1s) encoded in base64.
    BASE64.encode([1u8; KEY_SIZE])
}

#[test]
#[cfg_attr(miri, ignore)]
fn encrypt_decrypt_roundtrip() {
    let encryptor = EnvelopeEncryptor::new_from_base64_key("test-key", &sample_key()).expect("key");
    let sample_value = "test-secret-value";

    let bundle = encryptor.encrypt_string(sample_value).expect("encrypt");
    assert_eq!(bundle.key_id, "test-key");

    let decrypted = encryptor.decrypt_to_string(&bundle).expect("decrypt");
    assert_eq!(decrypted, sample_value);
}

#[test]
#[cfg_attr(miri, ignore)]
fn decrypt_with_wrong_key_id_fails() {
    let encryptor = EnvelopeEncryptor::new_from_base64_key("primary", &sample_key()).expect("key");
    let bundle = encryptor.encrypt_string("value").expect("encrypt");

    let other = EnvelopeEncryptor::new_from_base64_key("secondary", &sample_key()).expect("key");
    let err = other.decrypt(&bundle).expect_err("should fail");
    assert!(
        matches!(err, EncryptionError::KeyMismatch { .. }),
        "expected KeyMismatch error, got: {err}"
    );
}

/// The metadata fields sit inside the authentication boundary: editing
/// `created_at` (or any other metadata) on a stored bundle must break GCM
/// verification instead of decrypting successfully.
#[test]
#[cfg_attr(miri, ignore)]
fn tampered_metadata_fails_decryption() {
    let encryptor = EnvelopeEncryptor::new_from_base64_key("kms-1", &sample_key()).expect("key");
    let mut bundle = encryptor.encrypt_string("value").expect("encrypt");

    let original_created_at = bundle.created_at;
    bundle.created_at = original_created_at + jiff::SignedDuration::from_micros(1);
    assert!(matches!(
        encryptor.decrypt(&bundle),
        Err(EncryptionError::DecryptionFailure)
    ));
    bundle.created_at = original_created_at - jiff::SignedDuration::from_secs(1);
    assert!(matches!(
        encryptor.decrypt(&bundle),
        Err(EncryptionError::DecryptionFailure)
    ));
    bundle.created_at = original_created_at;
    encryptor
        .decrypt(&bundle)
        .expect("the untouched bundle still decrypts");
}

/// Two records sharing a `key_id` cannot have their ciphertexts (or their
/// whole bundles) swapped undetected: each ciphertext is bound to the exact
/// `created_at` it was encrypted with.
#[test]
#[cfg_attr(miri, ignore)]
fn same_key_id_bundles_cannot_be_swapped_or_redated() {
    let encryptor = EnvelopeEncryptor::new_from_base64_key("kms-1", &sample_key()).expect("key");
    let first = encryptor.encrypt_string("first-secret").expect("encrypt");
    // Coarse wall clocks (e.g. Windows' ~15.6 ms granularity) can stamp
    // adjacent encryptions identically, which makes the fixtures
    // indistinguishable by construction; re-encrypt until the clock gives
    // two distinct stamps so the swap assertions are always meaningful.
    let mut second = encryptor.encrypt_string("second-secret").expect("encrypt");
    let mut attempts = 0;
    while second.created_at == first.created_at {
        attempts += 1;
        assert!(
            attempts < 10_000,
            "clock never advanced between encryptions; tamper fixtures unusable"
        );
        second = encryptor.encrypt_string("second-secret").expect("encrypt");
    }
    assert_ne!(first.ciphertext, second.ciphertext);

    // Re-date one bundle to the other's timestamp: the swap of `created_at`
    // values must be rejected even though both carry the same `key_id`.
    let redated = EncryptedSecret {
        key_id: first.key_id.clone(),
        ciphertext: first.ciphertext.clone(),
        nonce: first.nonce.clone(),
        created_at: second.created_at,
    };
    assert!(matches!(
        encryptor.decrypt(&redated),
        Err(EncryptionError::DecryptionFailure)
    ));

    // A wholesale bundle move under a same-key record is likewise bound:
    // moving `second`'s ciphertext into `first`'s metadata fails.
    let moved = EncryptedSecret {
        key_id: first.key_id.clone(),
        ciphertext: second.ciphertext.clone(),
        nonce: second.nonce.clone(),
        created_at: first.created_at,
    };
    assert!(matches!(
        encryptor.decrypt(&moved),
        Err(EncryptionError::DecryptionFailure)
    ));

    // Both originals remain intact.
    encryptor
        .decrypt(&first)
        .expect("untouched first bundle decrypts");
    encryptor
        .decrypt(&second)
        .expect("untouched second bundle decrypts");
}

#[test]
fn metadata_aad_preserves_pre_epoch_encoding() {
    let timestamp: Timestamp = "1969-12-31T23:59:59.125Z".parse().unwrap();
    let expected = [
        1_u64.to_be_bytes().as_slice(),
        b"k",
        (-1_i64).to_be_bytes().as_slice(),
        125_000_000_u32.to_be_bytes().as_slice(),
    ]
    .concat();
    assert_eq!(metadata_aad("k", timestamp), expected);
}
