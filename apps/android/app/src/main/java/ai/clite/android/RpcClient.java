package ai.clite.android;

import org.json.JSONObject;
import java.io.IOException;
import java.util.Map;
import java.util.concurrent.*;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Consumer;
import okhttp3.*;

/** Native JSON-RPC peer. Credentials only travel in the Authorization header. */
public final class RpcClient implements AutoCloseable {
    public interface Listener {
        void opened();
        void event(JSONObject event);
        void question(Object id, String method, JSONObject params);
        void disconnected(String reason, boolean unauthorized);
    }
    private final OkHttpClient http = new OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS).pingInterval(20, TimeUnit.SECONDS)
        .followRedirects(false).followSslRedirects(false).build();
    private final ScheduledExecutorService timer = Executors.newSingleThreadScheduledExecutor();
    private final Map<Integer, CompletableFuture<JSONObject>> pending = new ConcurrentHashMap<>();
    private final AtomicInteger next = new AtomicInteger();
    private final Consumer<Runnable> dispatch;
    private final Listener listener;
    private volatile WebSocket socket;
    private volatile boolean closed;

    public RpcClient(Consumer<Runnable> dispatch, Listener listener) {
        this.dispatch = dispatch;
        this.listener = listener;
    }
    public static JSONObject json(Object... pairs) {
        JSONObject o = new JSONObject();
        try {
            for (int i = 0; i < pairs.length; i += 2) o.put((String)pairs[i], pairs[i + 1]);
        } catch (Exception e) { throw new IllegalArgumentException(e); }
        return o;
    }
    public static HttpUrl endpoint(String address, boolean debug) {
        HttpUrl url = HttpUrl.parse(address.trim());
        if (url == null || !url.username().isEmpty() || !url.password().isEmpty()
                || url.query() != null || url.fragment() != null) {
            throw new IllegalArgumentException("Masukkan URL server tanpa token, username, query, atau fragment.");
        }
        boolean local = url.host().equals("localhost") || url.host().equals("127.0.0.1") || url.host().equals("10.0.2.2");
        if (!url.isHttps() && !(debug && local)) {
            throw new IllegalArgumentException("Gunakan HTTPS untuk koneksi ke VPS.");
        }
        String path = url.encodedPath().replaceAll("/+$", "");
        return url.newBuilder().encodedPath(path + "/api/ws").build();
    }
    public void connect(String address, String token, boolean debug) {
        if (token.trim().isEmpty() || token.contains("\n") || token.contains("\r"))
            throw new IllegalArgumentException("Token akses wajib diisi dan harus satu baris.");
        Request request = new Request.Builder().url(endpoint(address, debug))
            .header("Authorization", "Bearer " + token.trim()).build();
        socket = http.newWebSocket(request, new WebSocketListener() {
            @Override public void onOpen(WebSocket ws, Response response) {
                socket = ws;
                dispatch.accept(() -> { if (!closed) listener.opened(); });
            }
            @Override public void onMessage(WebSocket ws, String text) {
                if (closed) return;
                try {
                    JSONObject msg = new JSONObject(text);
                    if (msg.has("method")) {
                        String method = msg.getString("method");
                        JSONObject params = msg.optJSONObject("params");
                        if (params == null) params = new JSONObject();
                        JSONObject p = params;
                        if (method.equals("event")) dispatch.accept(() -> listener.event(p));
                        else if (msg.has("id")) {
                            Object id = msg.get("id");
                            dispatch.accept(() -> listener.question(id, method, p));
                        }
                    } else if (msg.has("id")) {
                        CompletableFuture<JSONObject> future = pending.remove(msg.optInt("id", -1));
                        if (future == null) return;
                        JSONObject error = msg.optJSONObject("error");
                        if (error != null) future.completeExceptionally(new IOException(error.optString("message", "Permintaan ditolak")));
                        else future.complete(msg.optJSONObject("result") == null ? new JSONObject() : msg.getJSONObject("result"));
                    }
                } catch (Exception e) { fail("Respons server tidak valid.", false); ws.cancel(); }
            }
            @Override public void onClosing(WebSocket ws, int code, String reason) { ws.close(code, null); }
            @Override public void onClosed(WebSocket ws, int code, String reason) {
                fail("Koneksi terputus.", code == 4401 || code == 4403);
            }
            @Override public void onFailure(WebSocket ws, Throwable t, Response response) {
                boolean auth = response != null && (response.code() == 401 || response.code() == 403);
                // Do not expose URLs, headers, or TLS request internals in the UI/logs.
                fail(auth ? "Token ditolak atau host VPS belum diizinkan." : "Tidak dapat terhubung. Periksa jaringan, TLS, dan alamat VPS.", auth);
            }
        });
    }
    public CompletableFuture<JSONObject> request(String method, JSONObject params) {
        int id = next.incrementAndGet();
        CompletableFuture<JSONObject> f = new CompletableFuture<>();
        if (closed || socket == null) { f.completeExceptionally(new IOException("Belum terhubung")); return f; }
        pending.put(id, f);
        ScheduledFuture<?> timeout;
        try {
            timeout = timer.schedule(() -> {
                if (pending.remove(id) != null) f.completeExceptionally(new IOException("Server terlalu lama merespons."));
            }, 30, TimeUnit.SECONDS);
        } catch (RejectedExecutionException e) {
            pending.remove(id);
            f.completeExceptionally(new IOException("Koneksi ditutup"));
            return f;
        }
        f.whenComplete((v, e) -> timeout.cancel(false));
        if (!socket.send(json("jsonrpc", "2.0", "id", id, "method", method, "params", params).toString())) {
            pending.remove(id);
            f.completeExceptionally(new IOException("Koneksi tidak tersedia"));
        }
        return f;
    }
    public void answer(Object id, JSONObject result) {
        if (!closed && socket != null) socket.send(json("jsonrpc", "2.0", "id", id, "result", result).toString());
    }
    public void reject(Object id) {
        if (!closed && socket != null) socket.send(json("jsonrpc", "2.0", "id", id,
            "error", json("code", -32601, "message", "Unsupported server request")).toString());
    }
    private void fail(String reason, boolean auth) {
        if (closed) return;
        closed = true;
        pending.values().forEach(f -> f.completeExceptionally(new IOException(reason)));
        pending.clear();
        timer.shutdownNow();
        dispatch.accept(() -> listener.disconnected(reason, auth));
    }
    @Override public void close() {
        closed = true;
        pending.values().forEach(f -> f.completeExceptionally(new IOException("Koneksi ditutup")));
        pending.clear();
        if (socket != null) socket.close(1000, null);
        timer.shutdownNow();
        http.dispatcher().executorService().shutdown();
        http.connectionPool().evictAll();
    }
}
