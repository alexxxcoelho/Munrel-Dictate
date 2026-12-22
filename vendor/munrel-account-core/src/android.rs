// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The Android Keystore as a [`KeyWrapper`]: one AES-256-GCM key per service,
//! generated in and never leaving `AndroidKeyStore`. The Java VM comes from
//! the context the activity glue publishes (`ndk-context`).

use std::sync::Mutex;

use jni::objects::{JByteArray, JObject, JValue};
use jni::JNIEnv;
use jni::JavaVM;

use crate::phone::{KeyWrapper, Sealed, SystemError};

/// `Cipher.ENCRYPT_MODE` / `DECRYPT_MODE`.
const ENCRYPT: i32 = 1;
const DECRYPT: i32 = 2;
/// `KeyProperties.PURPOSE_ENCRYPT | PURPOSE_DECRYPT`.
const PURPOSES: i32 = 3;
const TAG_BITS: i32 = 128;
const PROVIDER: &str = "AndroidKeyStore";

/// Two first uses at once would each create a key, the second replacing the
/// one that sealed the first secret.
static KEYS: Mutex<()> = Mutex::new(());

pub(crate) struct AndroidKeystore {
    alias: String,
}

impl AndroidKeystore {
    pub(crate) fn new(service: &str) -> Self {
        Self {
            alias: format!("munrel.secrets.{service}"),
        }
    }
}

enum Failure {
    Jni(jni::errors::Error),
    System(SystemError),
}

impl From<jni::errors::Error> for Failure {
    fn from(error: jni::errors::Error) -> Self {
        Failure::Jni(error)
    }
}

/// Run `call` on an attached thread; no Java exception is left pending.
fn with_env<T>(call: impl FnOnce(&mut JNIEnv) -> Result<T, Failure>) -> Result<T, SystemError> {
    let unavailable = |what: &str| SystemError::Unavailable(format!("Android Keystore: {what}"));
    // Panics when no activity glue has published the context.
    let context = std::panic::catch_unwind(ndk_context::android_context)
        .map_err(|_| unavailable("no Android context"))?;
    // SAFETY: the pointer is the process's Java VM, published by the glue.
    let vm =
        unsafe { JavaVM::from_raw(context.vm().cast()) }.map_err(|_| unavailable("no Java VM"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|_| unavailable("thread not attached"))?;
    let result = env.with_local_frame(32, |env| call(env));
    result.map_err(|failure| match failure {
        Failure::System(error) => error,
        Failure::Jni(error) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            SystemError::Failed(format!("Android Keystore: {error}"))
        }
    })
}

/// The key under `alias`, or `None`.
fn existing_key<'a>(
    env: &mut JNIEnv<'a>,
    alias: &str,
) -> Result<Option<JObject<'a>>, jni::errors::Error> {
    let provider = env.new_string(PROVIDER)?;
    let store = env
        .call_static_method(
            "java/security/KeyStore",
            "getInstance",
            "(Ljava/lang/String;)Ljava/security/KeyStore;",
            &[JValue::Object(&provider)],
        )?
        .l()?;
    env.call_method(
        &store,
        "load",
        "(Ljava/security/KeyStore$LoadStoreParameter;)V",
        &[JValue::Object(&JObject::null())],
    )?;
    let alias = env.new_string(alias)?;
    let key = env
        .call_method(
            &store,
            "getKey",
            "(Ljava/lang/String;[C)Ljava/security/Key;",
            &[JValue::Object(&alias), JValue::Object(&JObject::null())],
        )?
        .l()?;
    Ok((!key.is_null()).then_some(key))
}

fn generate_key<'a>(env: &mut JNIEnv<'a>, alias: &str) -> Result<JObject<'a>, jni::errors::Error> {
    let algorithm = env.new_string("AES")?;
    let provider = env.new_string(PROVIDER)?;
    let generator = env
        .call_static_method(
            "javax/crypto/KeyGenerator",
            "getInstance",
            "(Ljava/lang/String;Ljava/lang/String;)Ljavax/crypto/KeyGenerator;",
            &[JValue::Object(&algorithm), JValue::Object(&provider)],
        )?
        .l()?;
    let alias = env.new_string(alias)?;
    let builder = env.new_object(
        "android/security/keystore/KeyGenParameterSpec$Builder",
        "(Ljava/lang/String;I)V",
        &[JValue::Object(&alias), JValue::Int(PURPOSES)],
    )?;
    for (setter, value) in [
        ("setBlockModes", "GCM"),
        ("setEncryptionPaddings", "NoPadding"),
    ] {
        let value = env.new_string(value)?;
        let array = env.new_object_array(1, "java/lang/String", &value)?;
        env.call_method(
            &builder,
            setter,
            "([Ljava/lang/String;)Landroid/security/keystore/KeyGenParameterSpec$Builder;",
            &[JValue::Object(&array)],
        )?;
    }
    env.call_method(
        &builder,
        "setKeySize",
        "(I)Landroid/security/keystore/KeyGenParameterSpec$Builder;",
        &[JValue::Int(256)],
    )?;
    let spec = env
        .call_method(
            &builder,
            "build",
            "()Landroid/security/keystore/KeyGenParameterSpec;",
            &[],
        )?
        .l()?;
    env.call_method(
        &generator,
        "init",
        "(Ljava/security/spec/AlgorithmParameterSpec;)V",
        &[JValue::Object(&spec)],
    )?;
    env.call_method(&generator, "generateKey", "()Ljavax/crypto/SecretKey;", &[])?
        .l()
}

fn cipher<'a>(env: &mut JNIEnv<'a>) -> Result<JObject<'a>, jni::errors::Error> {
    let transformation = env.new_string("AES/GCM/NoPadding")?;
    env.call_static_method(
        "javax/crypto/Cipher",
        "getInstance",
        "(Ljava/lang/String;)Ljavax/crypto/Cipher;",
        &[JValue::Object(&transformation)],
    )?
    .l()
}

/// `updateAAD` then `doFinal`.
fn finish(
    env: &mut JNIEnv,
    cipher: &JObject,
    aad: &[u8],
    input: &[u8],
) -> Result<Vec<u8>, jni::errors::Error> {
    let aad = env.byte_array_from_slice(aad)?;
    env.call_method(cipher, "updateAAD", "([B)V", &[JValue::Object(&aad)])?;
    let input = env.byte_array_from_slice(input)?;
    let output = env
        .call_method(cipher, "doFinal", "([B)[B", &[JValue::Object(&input)])?
        .l()?;
    env.convert_byte_array(JByteArray::from(output))
}

/// A key store that cannot give or make a key is unavailable.
fn no_key(env: &mut JNIEnv, error: jni::errors::Error) -> Failure {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
    Failure::System(SystemError::Unavailable(format!(
        "Android Keystore key: {error}"
    )))
}

impl KeyWrapper for AndroidKeystore {
    fn seal(&self, aad: &[u8], plain: &[u8]) -> Result<Sealed, SystemError> {
        with_env(|env| {
            let key = {
                let _keys = KEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                match existing_key(env, &self.alias) {
                    Ok(Some(key)) => key,
                    Ok(None) => generate_key(env, &self.alias).map_err(|e| no_key(env, e))?,
                    Err(error) => return Err(no_key(env, error)),
                }
            };
            let cipher = cipher(env)?;
            env.call_method(
                &cipher,
                "init",
                "(ILjava/security/Key;)V",
                &[JValue::Int(ENCRYPT), JValue::Object(&key)],
            )?;
            let ciphertext = finish(env, &cipher, aad, plain)?;
            // The key store picks the nonce; callers may not.
            let nonce = env.call_method(&cipher, "getIV", "()[B", &[])?.l()?;
            let nonce = env.convert_byte_array(JByteArray::from(nonce))?;
            Ok(Sealed { nonce, ciphertext })
        })
    }

    fn open(&self, aad: &[u8], sealed: &Sealed) -> Result<Option<Vec<u8>>, SystemError> {
        with_env(|env| {
            let key = match existing_key(env, &self.alias) {
                Ok(Some(key)) => key,
                Ok(None) => return Ok(None),
                Err(error) => return Err(no_key(env, error)),
            };
            let cipher = cipher(env)?;
            let nonce = env.byte_array_from_slice(&sealed.nonce)?;
            let spec = env.new_object(
                "javax/crypto/spec/GCMParameterSpec",
                "(I[B)V",
                &[JValue::Int(TAG_BITS), JValue::Object(&nonce)],
            )?;
            env.call_method(
                &cipher,
                "init",
                "(ILjava/security/Key;Ljava/security/spec/AlgorithmParameterSpec;)V",
                &[
                    JValue::Int(DECRYPT),
                    JValue::Object(&key),
                    JValue::Object(&spec),
                ],
            )?;
            match finish(env, &cipher, aad, &sealed.ciphertext) {
                Ok(plain) => Ok(Some(plain)),
                Err(jni::errors::Error::JavaException) => {
                    let thrown = env.exception_occurred()?;
                    env.exception_clear()?;
                    // Sealed by another key: it can never be opened.
                    if env.is_instance_of(&thrown, "javax/crypto/AEADBadTagException")? {
                        Ok(None)
                    } else {
                        Err(Failure::System(SystemError::Failed(
                            "Android Keystore: decryption failed".into(),
                        )))
                    }
                }
                Err(error) => Err(error.into()),
            }
        })
    }
}
