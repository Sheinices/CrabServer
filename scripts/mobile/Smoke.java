import android.content.Context;
import org.crabserver.CrabServerKit;

import java.io.BufferedReader;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.net.ConnectException;
import java.net.HttpURLConnection;
import java.net.InetSocketAddress;
import java.net.Proxy;
import java.net.ServerSocket;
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

    private static void checkNetwork(int port) throws Exception {
        for (String invalid : new String[]{"0.0.0.0", "127.0.0.1", "192.0.2.1", "::", "localhost"}) {
            try {
                CrabServerKit.setLanAddress(invalid);
                throw new AssertionError("Accepted non-LAN address " + invalid);
            } catch (IllegalArgumentException expected) {
                // Hostnames, public addresses and wildcard binds must never be accepted.
            }
        }
        CrabServerKit.setLanAddress("");
        String address = System.getenv("CRAB_TEST_LAN_IPV4");
        if (address == null || address.isEmpty()) {
            return;
        }
        InetSocketAddress target = new InetSocketAddress(address, port);
        try (ServerSocket occupied = new ServerSocket()) {
            occupied.bind(target);
            try {
                CrabServerKit.setLanAddress(address);
                throw new AssertionError("Claimed an occupied LAN port");
            } catch (IOException expected) {
                checkJournal(port, "owner:test-password", 200);
            }
        }
        CrabServerKit.setLanAddress(address);
        CrabServerKit.setLanAddress(address);
        URL url = new URL("http://" + address + ":" + port + "/version");
        HttpURLConnection connection = (HttpURLConnection) url.openConnection(Proxy.NO_PROXY);
        connection.setConnectTimeout(3000);
        connection.setReadTimeout(3000);
        try {
            if (connection.getResponseCode() != 401) {
                throw new AssertionError("The extra listener bypassed authentication");
            }
        } finally {
            connection.disconnect();
        }
        CrabServerKit.setLanAddress("");
        try (Socket client = new Socket()) {
            client.connect(target, 3000);
            throw new AssertionError("LAN port still open");
        } catch (ConnectException expected) {
            checkJournal(port, "owner:test-password", 200);
        }
        // The normal stop path must close the extra socket too.
        CrabServerKit.setLanAddress(address);
        System.out.println("Java LAN sharing, authentication and loopback continuity OK");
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
            checkNetwork(secured);
            if (new File(directory, "accs.db").exists()) {
                throw new AssertionError("Embedded account persisted");
            }
            System.out.println("Java WAF origin and authenticated journal OK");
        } finally {
            CrabServerKit.stop();
        }
        String address = System.getenv("CRAB_TEST_LAN_IPV4");
        if (address != null && !address.isEmpty()) {
            try (ServerSocket released = new ServerSocket()) {
                released.bind(new InetSocketAddress(address, secured));
            }
        }
    }
}
