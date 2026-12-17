import android.content.Context;
import org.crabserver.CrabServerKit;

import java.io.BufferedReader;
import java.io.File;
import java.io.InputStreamReader;
import java.net.HttpURLConnection;
import java.net.Socket;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.util.Base64;

public final class Smoke {
    private static void checkOrigin(int port, String origin, int code) throws Exception {
        try (Socket client = new Socket("127.0.0.1", port)) {
            client.setSoTimeout(5000);
            String request = "GET /echo HTTP/1.1\r\nHost: 127.0.0.1:" + port
                    + "\r\nOrigin: " + origin + "\r\nConnection: close\r\n\r\n";
            client.getOutputStream().write(request.getBytes(StandardCharsets.US_ASCII));
            BufferedReader reader = new BufferedReader(
                    new InputStreamReader(client.getInputStream(), StandardCharsets.US_ASCII));
            String status = reader.readLine();
            if (status == null || !status.startsWith("HTTP/1.1 " + code + " ")) {
                throw new AssertionError("Unexpected response for " + origin + " " + status);
            }
        }
    }

    private static void checkJournal(int port, String credentials, int expected) throws Exception {
        URL url = new URL("http://127.0.0.1:" + port + "/waf/activity");
        HttpURLConnection connection = (HttpURLConnection) url.openConnection();
        connection.setConnectTimeout(5000);
        connection.setReadTimeout(5000);
        if (credentials != null) {
            byte[] data = credentials.getBytes(StandardCharsets.UTF_8);
            connection.setRequestProperty("Authorization", "Basic " + Base64.getEncoder().encodeToString(data));
        }
        try {
            if (connection.getResponseCode() != expected) {
                throw new AssertionError("Unexpected journal response " + connection.getResponseCode());
            }
            if (expected == 200) {
                try (BufferedReader input = new BufferedReader(
                        new InputStreamReader(connection.getInputStream(), StandardCharsets.UTF_8))) {
                    String report = input.readLine();
                    if (report == null || !report.contains("\"status\":401") || report.contains("test-password")) {
                        throw new AssertionError("Missing or unsafe WAF event");
                    }
                }
            }
        } finally {
            connection.disconnect();
        }
    }

    public static void main(String[] args) throws Exception {
        File directory = new File(args[0], "CrabServer тест");
        Context context = new Context();
        int port = CrabServerKit.start(context, 0, directory);
        try {
            if (port <= 0 || !CrabServerKit.isRunning() || CrabServerKit.port() != port) {
                throw new AssertionError("Unexpected port");
            }
            try {
                CrabServerKit.start(context, 0, directory);
                throw new AssertionError("Second start should fail");
            } catch (IllegalStateException expected) {
                // There may be only one embedded server.
            }
            URL url = new URL("http://127.0.0.1:" + port + "/echo");
            HttpURLConnection connection = (HttpURLConnection) url.openConnection();
            connection.setConnectTimeout(5000);
            connection.setReadTimeout(5000);
            try (BufferedReader input = new BufferedReader(
                    new InputStreamReader(connection.getInputStream(), StandardCharsets.UTF_8))) {
                String echo = input.readLine();
                if (echo == null || !echo.startsWith("CrabServer ")) {
                    throw new AssertionError("Unexpected /echo response");
                }
                System.out.println("Java /echo " + echo);
            } finally {
                connection.disconnect();
            }
        } finally {
            CrabServerKit.stop();
        }
        if (CrabServerKit.isRunning() || CrabServerKit.port() != 0) {
            throw new AssertionError("Port still active after stop");
        }
        if (CrabServerKit.start(context, port, directory) != port) {
            throw new AssertionError("Port was not released");
        }
        CrabServerKit.stop();

        try {
            CrabServerKit.startForPlayer(context, port, directory, "*");
            throw new AssertionError("Wildcard must be rejected");
        } catch (IllegalArgumentException expected) {
            // Access for a web player requires one exact origin.
        }
        String player = "https://player.example.org:8443";
        int reopened = CrabServerKit.startForPlayer(context, port, directory, player);
        try {
            checkOrigin(reopened, player, 200);
            checkOrigin(reopened, "https://player.example.org", 403);
        } finally {
            CrabServerKit.stop();
        }

        String blocked = "https://zorya-tv.pages.dev";
        int limited = CrabServerKit.startForPlayer(context, port, directory, blocked);
        try {
            checkOrigin(limited, blocked, 403);
        } finally {
            CrabServerKit.stop();
        }

        int secured = CrabServerKit.startConfigured(
                context, port, directory, false, "owner", "test-password", false);
        try {
            checkJournal(secured, null, 401);
            checkJournal(secured, "owner:test-password", 200);
            if (new File(directory, "accs.db").exists()) {
                throw new AssertionError("Embedded account persisted");
            }
            System.out.println("Java WAF origin and authenticated journal OK");
        } finally {
            CrabServerKit.stop();
        }
    }
}
