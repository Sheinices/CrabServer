#ifndef CRAB_SERVER_TSBRIDGE_H
#define CRAB_SERVER_TSBRIDGE_H

#ifdef __cplusplus
extern "C" {
#endif

/* Compatibility ABI for applications using the Objective-C TSBridge wrapper.
 * A successful start returns an opaque nonzero handle, released by TSStop.
 * The application owns the NUL-terminated UTF-8 cacheDir string.
 */
unsigned long long TSStart(char *cacheDir, int port, int maxDiskMB, int noUpload);
void TSStop(unsigned long long handle);
int TSGetPort(unsigned long long handle);

#ifdef __cplusplus
}
#endif

#endif
