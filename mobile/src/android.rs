use jni::{
    EnvUnowned,
    errors::ThrowRuntimeExAndDefault,
    jni_mangle,
    objects::{JClass, JObject, JString},
    sys::jint,
};

use super::{
    Client, INVALID_ARGUMENTS, START_FAILED, acquire, current_port, guarded, start, start_client,
    stop,
};

fn set_lan_address(address: &str) -> Result<i32, i32> {
    let ip = if address.is_empty() {
        None
    } else {
        let ip = address
            .parse::<std::net::Ipv4Addr>()
            .map_err(|_| INVALID_ARGUMENTS)?;
        if !ip.is_private() {
            return Err(INVALID_ARGUMENTS);
        }
        Some(ip)
    };
    let slot = acquire()?;
    let instance = slot.as_ref().ok_or(START_FAILED)?;
    instance
        .runtime
        .block_on(instance.server.set_lan_address(ip))
        .map_err(|_| START_FAILED)?;
    Ok(0)
}

#[jni_mangle("org.crabserver.CrabServerKit")]
pub fn native_set_lan_address<'local>(
    mut unowned: EnvUnowned<'local>,
    _: JClass<'local>,
    address: JString<'local>,
) -> jint {
    unowned
        .with_env(|env| -> jni::errors::Result<jint> {
            let address = address.try_to_string(env)?;
            Ok(guarded(|| set_lan_address(&address)))
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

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
