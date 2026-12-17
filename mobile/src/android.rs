use jni::{
    EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    jni_mangle,
    objects::{JClass, JObject, JString},
    sys::jint,
};

use super::{Client, current_port, guarded, start, start_client, stop};

#[jni_mangle("org.crabserver.CrabServerKit")]
#[allow(clippy::too_many_arguments)]
pub fn native_start_configured<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    context: JObject<'local>,
    port: jint,
    path: JString<'local>,
    webdav: jint,
    user: JString<'local>,
    password: JString<'local>,
    ffprobe: JString<'local>,
    prisma: jint,
) -> jint {
    unowned
        .with_env(|env| -> jni::errors::Result<jint> {
            #[cfg(target_os = "android")]
            rustls_platform_verifier::android::init_with_env(env, context)?;
            #[cfg(not(target_os = "android"))]
            let _ = context;
            let path = path.try_to_string(env)?;
            let client = Client::Configured {
                webdav: webdav != 0,
                prisma: prisma != 0,
                user: &user.try_to_string(env)?,
                password: &password.try_to_string(env)?,
                ffprobe: &ffprobe.try_to_string(env)?,
            };
            Ok(guarded(|| start_client(port, &path, client)))
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[jni_mangle("org.crabserver.CrabServerKit")]
pub fn native_start<'local>(
    unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    context: JObject<'local>,
    port: jint,
    path: JString<'local>,
) -> jint {
    start_context(unowned, context, port, path, None)
}

#[jni_mangle("org.crabserver.CrabServerKit")]
pub fn native_start_for_player<'local>(
    unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    context: JObject<'local>,
    port: jint,
    path: JString<'local>,
    origin: JString<'local>,
) -> jint {
    start_context(unowned, context, port, path, Some(origin))
}

fn start_context<'local>(
    mut unowned: EnvUnowned<'local>,
    context: JObject<'local>,
    port: jint,
    path: JString<'local>,
    origin: Option<JString<'local>>,
) -> jint {
    unowned
        .with_env(|env| -> jni::errors::Result<jint> {
            // Use the application Context, not an Activity, for process-wide TLS.
            #[cfg(target_os = "android")]
            rustls_platform_verifier::android::init_with_env(env, context)?;
            #[cfg(not(target_os = "android"))]
            let _ = context;
            let path = path.try_to_string(env)?;
            let origin = origin.map(|origin| origin.try_to_string(env)).transpose()?;
            Ok(guarded(|| start(port, &path, origin.as_deref())))
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

#[jni_mangle("org.crabserver.CrabServerKit")]
pub fn native_stop(_: EnvUnowned<'_>, _: JClass<'_>) -> jint {
    guarded(stop)
}

#[jni_mangle("org.crabserver.CrabServerKit")]
pub fn native_port(_: EnvUnowned<'_>, _: JClass<'_>) -> jint {
    guarded(current_port)
}
