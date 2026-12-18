package org.crabserver;

import android.content.Context;

import java.io.File;
import java.io.IOException;
import java.util.Objects;

/** One in-process CrabServer. Starts on 127.0.0.1 only. */
public final class CrabServerKit {
    static {
        System.loadLibrary("crabserver_kit");
    }

    private CrabServerKit() {}

    /**
     * Start on a worker thread. Use port 0 to choose an available port and a
     * private directory such as new File(context.getFilesDir(), "crabserver").
     * Returns the actual TCP port once the server is ready.
     */
    public static int start(Context context, int port, File directory) throws IOException {
        return launch(context, port, directory, null);
    }

    /**
     * Allow one trusted HTTP(S) web origin to control playback for this session.
     * The server still listens only on 127.0.0.1. Do not pass an untrusted URL.
     */
    public static int startForPlayer(
            Context context, int port, File directory, String origin) throws IOException {
        return launch(context, port, directory, Objects.requireNonNull(origin, "origin"));
    }

    /** Use empty strings to disable authentication. Only run the app's bundled ffprobe. */
    public static int startConfigured(
            Context context, int port, File directory, boolean webdav,
            String username, String password, boolean ffprobe) throws IOException {
        return startConfigured(context, port, directory, webdav, username, password, ffprobe, false);
    }

    /**
     * Compatibility overload. The final flag grants access to the legacy web player origins.
     * Keep it false in new apps. Use startForPlayer to allow one explicit trusted origin.
     */
    public static int startConfigured(
            Context context, int port, File directory, boolean webdav,
            String username, String password, boolean ffprobe, boolean prisma) throws IOException {
        Context application = context.getApplicationContext();
        String binary = ffprobe
                ? new File(application.getApplicationInfo().nativeLibraryDir, "libffprobe.so").getPath()
                : "";
        return checked(nativeStartConfigured(
                application, port, directory.getAbsolutePath(), webdav ? 1 : 0,
                Objects.requireNonNull(username), Objects.requireNonNull(password), binary,
                prisma ? 1 : 0));
    }

    private static int launch(
            Context context, int port, File directory, String origin) throws IOException {
        Objects.requireNonNull(directory, "directory");
        Context application = Objects.requireNonNull(
                context.getApplicationContext(), "application context");
        if (port < 0 || port > 65535 || !directory.isAbsolute()) {
            throw new IllegalArgumentException("Expected a valid port and an absolute directory");
        }

        String path = directory.getAbsolutePath();
        int result = origin == null
                ? nativeStart(application, port, path)
                : nativeStartForPlayer(application, port, path, origin);
        return checked(result);
    }

    private static int checked(int result) throws IOException {
        if (result == -1) {
            throw new IllegalArgumentException("Invalid directory, port or HTTP(S) player origin");
        }
        if (result == -2) {
            throw new IllegalStateException("CrabServer is already running");
        }
        if (result <= 0) {
            throw new IOException("CrabServer could not start (" + result + ")");
        }
        return result;
    }

    /** Shut down the server and release its data directory on a worker thread. */
    public static void stop() throws IOException {
        int result = nativeStop();
        if (result < 0) {
            throw new IOException("CrabServer could not stop (" + result + ")");
        }
    }

    /** Return the loopback port or zero when stopped. */
    public static int port() {
        int result = nativePort();
        if (result < 0) {
            throw new IllegalStateException("CrabServer status unavailable (" + result + ")");
        }
        return result;
    }

    public static boolean isRunning() {
        return port() > 0;
    }

    /**
     * On a worker thread, share the running server on a private Wi-Fi or
     * Ethernet IPv4 address. Pass an empty string on disconnect. This does
     * not restart playback or change the loopback port.
     */
    public static void setLanAddress(String address) throws IOException {
        int result = nativeSetLanAddress(Objects.requireNonNull(address));
        if (result == -1) {
            throw new IllegalArgumentException("Expected a private IPv4 address");
        }
        if (result != 0) {
            throw new IOException("Could not update the LAN listener (" + result + ")");
        }
    }

    private static native int nativeStart(Context context, int port, String directory);
    private static native int nativeStartForPlayer(
            Context context, int port, String directory, String origin);

    // Stable reflective interface of the separately installed CrabPlay module.
    public static native int nativeStartConfigured(
            Context context, int port, String directory, int webdav,
            String username, String password, String ffprobe, int prisma);
    public static native int nativeSetLanAddress(String address);
    public static native int nativeStop();
    public static native int nativePort();
}
