#ifndef CRAB_SERVER_KIT_H
#define CRAB_SERVER_KIT_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum CrabServerError {
    CrabServerInvalidArguments = -1,
    CrabServerAlreadyStarted = -2,
    CrabServerStartFailed = -3,
    CrabServerStopFailed = -4,
    CrabServerInternalError = -5
};

/**
 * Start a server on 127.0.0.1. Pass 0 for an available port. The directory
 * must be an absolute, NUL-terminated UTF-8 path owned by this application.
 * It only needs to remain valid until this function returns.
 * Returns the bound port or a negative CrabServerError.
 * Call start and stop off the UI thread.
 */
int32_t CrabServerStart(int32_t port, const char *directory);

/**
 * As above, allowing one trusted HTTP(S) origin to control playback.
 * Pass an exact UTF-8 origin such as "https://player.example.org:8443".
 * The origin is required and is never persisted. No LAN listener is added.
 */
int32_t CrabServerStartForPlayer(int32_t port, const char *directory, const char *origin);

/** Return zero on success, including when the server is already stopped. */
int32_t CrabServerStop(void);

/** Return the listening port, zero when stopped or a negative error. */
int32_t CrabServerPort(void);
bool CrabServerIsRunning(void);

#ifdef __cplusplus
}
#endif

#endif
