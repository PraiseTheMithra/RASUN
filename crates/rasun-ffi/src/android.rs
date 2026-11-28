//! Android must supply its application context before the HTTP TLS verifier runs.

use std::sync::atomic::{AtomicBool, Ordering};

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JObject};
use jni::{EnvUnowned, jni_mangle};

static INITIALIZED: AtomicBool = AtomicBool::new(false);

#[allow(non_snake_case)]
#[jni_mangle("org.rasun.android.RasunAndroid")]
pub extern "system" fn initializeTls<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    context: JObject<'local>,
) {
    // JNI's wrapper catches panics and forwards failures as Java exceptions;
    // an initialization failure must never unwind through the native boundary.
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            rustls_platform_verifier::android::init_with_env(env, context)?;
            INITIALIZED.store(true, Ordering::Release);
            Ok(())
        })
        .resolve::<ThrowRuntimeExAndDefault>();
}

pub(super) fn ensure_initialized() -> Result<(), crate::BindingError> {
    if INITIALIZED.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(crate::BindingError::InvalidConfiguration {
            reason: "Call RasunAndroid.initialize(applicationContext) before starting the service"
                .into(),
        })
    }
}
