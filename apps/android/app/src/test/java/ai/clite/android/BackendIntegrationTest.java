package ai.clite.android;

import org.junit.Test;
import java.util.concurrent.*;
import org.json.*;
import static org.junit.Assert.*;
import static org.junit.Assume.assumeNotNull;
import static ai.clite.android.RpcClient.json;

/** Runs against a real mock-provider Python backend via scripts/smoke_backend.py. */
public class BackendIntegrationTest {
    @Test public void mockChatHistoryAndReconnectWithActualBackend() throws Exception {
        String address = System.getenv("CLITE_ANDROID_TEST_SERVER");
        String token = System.getenv("CLITE_ANDROID_TEST_TOKEN");
        assumeNotNull(address, token);
        CountDownLatch ready = new CountDownLatch(1), complete = new CountDownLatch(1);
        ChatState state = new ChatState();
        RpcClient.Listener listener = new RpcClient.Listener() {
            public void opened() { ready.countDown(); }
            public void event(JSONObject e) { synchronized(state) { if (e.optString("session_id").equals(state.id)) state.event(e); } if (e.optString("type").equals("turn.complete")) complete.countDown(); }
            public void question(Object id, String method, JSONObject p) { fail("Unexpected server question"); }
            public void disconnected(String reason, boolean auth) {}
        };
        try (RpcClient client = new RpcClient(Runnable::run, listener)) {
            client.connect(address, token, true); assertTrue(ready.await(10, TimeUnit.SECONDS));
            JSONObject info = client.request("system.info", json()).get(10, TimeUnit.SECONDS);
            assertEquals("mock", info.getString("provider"));
            JSONObject created = client.request("session.create", json("platform", "android")).get(10, TimeUnit.SECONDS);
            synchronized(state) { state.info(created); }
            client.request("prompt.submit", json("session_id", state.id, "text", "hello from Android")).get(10, TimeUnit.SECONDS);
            assertTrue(complete.await(20, TimeUnit.SECONDS));
            synchronized(state) {
                assertTrue(state.messages.stream().anyMatch(m -> m.role.equals("assistant") && m.text.equals("You said: hello from Android")));
                assertFalse(state.busy);
            }
            JSONObject history = client.request("session.history", json("session_id", state.id)).get(10, TimeUnit.SECONDS);
            assertTrue(history.getJSONArray("messages").toString().contains("hello from Android"));
            JSONObject sessions = client.request("session.list", json("limit", 20)).get(10, TimeUnit.SECONDS);
            assertTrue(sessions.getJSONArray("sessions").length() > 0);
        }
        // A new connection must reattach the same runtime and retrieve its settled transcript.
        Thread.sleep(350);
        CountDownLatch reopened = new CountDownLatch(1);
        RpcClient.Listener second = new RpcClient.Listener() {
            public void opened() { reopened.countDown(); }
            public void event(JSONObject e) {}
            public void question(Object id, String m, JSONObject p) {}
            public void disconnected(String r, boolean a) {}
        };
        try (RpcClient client = new RpcClient(Runnable::run, second)) {
            client.connect(address, token, true); assertTrue(reopened.await(10, TimeUnit.SECONDS));
            JSONObject attached = client.request("session.attach", json("session_id", state.id, "last_seq", state.lastSeq)).get(10, TimeUnit.SECONDS);
            assertEquals(state.id, attached.getJSONObject("session").getString("session_id"));
            assertTrue(client.request("session.history", json("session_id", state.id)).get(10, TimeUnit.SECONDS).toString().contains("hello from Android"));
        }
    }
}
