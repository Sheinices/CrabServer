// Host-only stand-in. The AAR itself compiles against the Android SDK.
package android.content;

public class Context {
    public static final class ApplicationInfo {
        public final String nativeLibraryDir = System.getProperty("java.library.path");
    }

    public ApplicationInfo getApplicationInfo() {
        return new ApplicationInfo();
    }

    public Context getApplicationContext() {
        return this;
    }
}
