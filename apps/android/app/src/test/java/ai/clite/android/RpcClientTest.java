package ai.clite.android;

import okhttp3.*;
import okhttp3.mockwebserver.*;
import org.json.*;
import org.junit.Test;
import java.util.concurrent.*;
import static org.junit.Assert.*;
import static ai.clite.android.RpcClient.json;

public class RpcClientTest {
    static class Events implements RpcClient.Listener {
        final CountDownLatch open = new CountDownLatch(1), event = new CountDownLatch(1), failed = new CountDownLatch(1);
        volatile boolean unauthorized;
        volatile JSONObject received;
        public void opened() { open.countDown(); }
        public void event(JSONObject e) { received = e; event.countDown(); }
        public void question(Object id, String method, JSONObject params) {}
        public void disconnected(String reason, boolean auth) { unauthorized = auth; failed.countDown(); }
    }
    @Test public void validatesHttpsAndPreservesReverseProxyPrefix() {
        assertEquals("https://example.com/clite/api/ws", RpcClient.endpoint("https://example.com/clite/", false).toString());
        for (String address : new String[]{"http://example.com", "https://user:pw@example.com", "https://example.com/?token=secret", "https://example.com/#token=secret", "not a url"}) {
            assertThrows(IllegalArgumentException.class, () -> RpcClient.endpoint(address, false));
        }
        assertThrows(IllegalArgumentException.class, () -> RpcClient.endpoint("http://10.0.2.2:8765", false));
        assertEquals("http://10.0.2.2:8765/api/ws", RpcClient.endpoint("http://10.0.2.2:8765", true).toString());
    }
    @Test public void authenticatesInHeaderAndRoutesResponsesEventsAndQuestions() throws Exception {
        try (MockWebServer server = new MockWebServer()) {
            CountDownLatch answered = new CountDownLatch(1);
            server.enqueue(new MockResponse().withWebSocketUpgrade(new WebSocketListener() {
                @Override public void onClosing(WebSocket ws, int code, String reason) { ws.close(code, null); }
                @Override public void onMessage(WebSocket ws, String text) {
                    try {
                        JSONObject m = new JSONObject(text);
                        if (m.has("method")) {
                            ws.send(json("jsonrpc", "2.0", "id", m.get("id"), "result", json("ok", true)).toString());
                            ws.send(json("jsonrpc", "2.0", "method", "event", "params", json("type", "message.delta", "session_id", "s1", "seq", 1, "payload", json("text", "hello"))).toString());
                            ws.send(json("jsonrpc", "2.0", "id", "srq-1", "method", "approval.request", "params", json("command", "dangerous command")).toString());
                        } else if (m.get("id").equals("srq-1") && m.getJSONObject("result").getString("choice").equals("deny")) answered.countDown();
                    } catch (Exception e) { throw new RuntimeException(e); }
                }
            }));
            Events events = new Events();
            RpcClient[] ref = new RpcClient[1];
            RpcClient.Listener listener = new RpcClient.Listener() {
                public void opened() { events.opened(); }
                public void event(JSONObject e) { events.event(e); }
                public void disconnected(String s, boolean a) { events.disconnected(s, a); }
                public void question(Object id, String method, JSONObject p) { ref[0].answer(id, json("choice", "deny")); }
            };
            try (RpcClient client = new RpcClient(Runnable::run, listener)) {
                ref[0] = client;
                client.connect(server.url("/").toString(), "test-token", true);
                assertTrue(events.open.await(5, TimeUnit.SECONDS));
                assertTrue(client.request("system.info", json()).get(5, TimeUnit.SECONDS).getBoolean("ok"));
                assertTrue(events.event.await(5, TimeUnit.SECONDS));
                assertTrue(answered.await(5, TimeUnit.SECONDS));
                RecordedRequest request = server.takeRequest(5, TimeUnit.SECONDS);
                assertEquals("Bearer test-token", request.getHeader("Authorization"));
                assertEquals("/api/ws", request.getPath()); assertNull(request.getHeader("Origin"));
                assertEquals("hello", events.received.getJSONObject("payload").getString("text"));
            }
        }
    }
    @Test public void rejectedTokenStopsConnectionAndDoesNotRedirectCredentials() throws Exception {
        try (MockWebServer server = new MockWebServer()) {
            server.enqueue(new MockResponse().setResponseCode(403));
            Events e = new Events();
            try (RpcClient client = new RpcClient(Runnable::run, e)) {
                client.connect(server.url("/").toString(), "wrong", true);
                assertTrue(e.failed.await(5, TimeUnit.SECONDS)); assertTrue(e.unauthorized);
                assertThrows(ExecutionException.class, () -> client.request("system.info", json()).get(1, TimeUnit.SECONDS));
            }
        }
    }
    @Test public void closingSocketRejectsPendingRequests() throws Exception {
        try (MockWebServer server = new MockWebServer()) {
            server.enqueue(new MockResponse().withWebSocketUpgrade(new WebSocketListener() {
                @Override public void onClosing(WebSocket ws, int code, String reason) { ws.close(code, null); }
            }));
            Events e = new Events();
            try (RpcClient client = new RpcClient(Runnable::run, e)) {
                client.connect(server.url("/").toString(), "test", true);
                assertTrue(e.open.await(5, TimeUnit.SECONDS));
                CompletableFuture<JSONObject> pending = client.request("slow.method", json());
                client.close();
                assertThrows(ExecutionException.class, () -> pending.get(1, TimeUnit.SECONDS));
            }
        }
    }
}
