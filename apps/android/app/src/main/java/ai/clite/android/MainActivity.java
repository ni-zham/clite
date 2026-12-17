package ai.clite.android;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.res.Configuration;
import android.graphics.Color;
import android.graphics.Typeface;
import android.graphics.drawable.GradientDrawable;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.text.Editable;
import android.text.TextWatcher;
import android.text.InputType;
import android.view.Gravity;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.InputMethodManager;
import android.content.Context;
import android.widget.*;
import org.json.*;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.function.Consumer;
import static ai.clite.android.RpcClient.json;

public final class MainActivity extends Activity {
    private final Handler main = new Handler(Looper.getMainLooper());
    private final List<AlertDialog> dialogs = new ArrayList<>();
    private TokenStore store;
    private RpcClient client;
    private ChatState chat = new ChatState();
    private JSONArray sessions = new JSONArray();
    private LinearLayout root, body, messageList;
    private TextView connectionLabel, chatTitle, chatSubtitle, sendButton;
    private ScrollView transcript;
    private EditText composer;
    private String screen = "list", connection = "Belum terhubung", draft = "", restoreId = "";
    private boolean online, foreground, loading, unauthorized, redrawPending, dark;
    private int attempts;
    private int bg, surface, ink, muted, line, incoming, outgoing;
    /** The one accent, the dashboard's teal; the rest are warm neutrals. */
    private static final int ACCENT = 0xff0b6e69;

    @Override public void onCreate(Bundle state) {
        super.onCreate(state);
        store = new TokenStore(this);
        dark = (getResources().getConfiguration().uiMode & Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES;
        bg = dark ? 0xff171716 : 0xfff7f7f5;
        surface = dark ? 0xff1f1f1d : Color.WHITE;
        ink = dark ? 0xffebe9e4 : 0xff1d1c1a;
        muted = dark ? 0xffa09d95 : 0xff6d6a63;
        line = dark ? 0xff353430 : 0xffdedcd6;
        incoming = dark ? 0xff2a2926 : Color.WHITE;
        outgoing = dark ? 0xff223432 : 0xffe9f3f2;
        getWindow().setStatusBarColor(surface);
        getWindow().setNavigationBarColor(surface);
        if (!dark) getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_LIGHT_STATUS_BAR | View.SYSTEM_UI_FLAG_LIGHT_NAVIGATION_BAR);
        if (state != null) {
            restoreId = state.getString("stored", ""); draft = state.getString("draft", "");
        }
        if (store.address().isEmpty()) showSettings(); else showList();
    }
    @Override protected void onStart() {
        super.onStart(); foreground = true;
        if (!store.address().isEmpty() && !unauthorized) connect();
    }
    @Override protected void onStop() {
        foreground = false;
        main.removeCallbacks(retry);
        disconnect();
        super.onStop();
    }
    @Override protected void onSaveInstanceState(Bundle out) {
        out.putString("stored", chat.storedId.isEmpty() ? restoreId : chat.storedId);
        out.putString("draft", draft);
        super.onSaveInstanceState(out);
    }
    @Override public void onBackPressed() {
        if (!screen.equals("list") && !store.address().isEmpty()) showList(); else super.onBackPressed();
    }
    private final Runnable retry = () -> { if (foreground && !unauthorized) connect(); };
    private void disconnect() {
        RpcClient old = client; client = null; online = false; loading = false;
        if (old != null) old.close();
        for (AlertDialog d : new ArrayList<>(dialogs)) d.dismiss();
        dialogs.clear();
        updateConnection();
    }
    private void connect() {
        if (!foreground || online) return;
        main.removeCallbacks(retry);
        disconnect();
        connection = "Menghubungkan…";
        updateConnection();
        final RpcClient[] ref = new RpcClient[1];
        RpcClient c = new RpcClient(this::runOnUiThread, new RpcClient.Listener() {
            private boolean current() { return client == ref[0] && foreground; }
            @Override public void opened() {
                if (!current()) return;
                online = true; attempts = 0; unauthorized = false;
                connection = "Terhubung ke VPS"; updateConnection();
                request("system.info", json(), info -> {
                    chat.model = info.optString("model");
                    if (!info.optBoolean("configured")) toast("Atur provider dan model di VPS terlebih dahulu.");
                    refreshSessions();
                    if (!chat.id.isEmpty()) reattach();
                    else if (!restoreId.isEmpty()) openSession(restoreId);
                });
            }
            @Override public void event(JSONObject event) {
                if (!current() || !event.optString("session_id").equals(chat.id)) return;
                chat.event(event); scheduleMessages();
                if (event.optString("type").equals("turn.complete")) refreshSessions();
            }
            @Override public void question(Object id, String method, JSONObject params) {
                if (current()) showQuestion(ref[0], id, method, params);
            }
            @Override public void disconnected(String reason, boolean auth) {
                if (!current()) return;
                disconnect(); unauthorized = auth; connection = reason;
                updateConnection();
                if (!auth) main.postDelayed(retry, Math.min(30000, 1000L << Math.min(attempts++, 5)));
            }
        });
        ref[0] = c; client = c;
        try { c.connect(store.address(), store.token(), BuildConfig.DEBUG); }
        catch (Exception e) {
            disconnect(); unauthorized = true; connection = "Periksa alamat server dan token di Pengaturan.";
            updateConnection();
        }
    }
    private void request(String method, JSONObject params, Consumer<JSONObject> success) {
        RpcClient c = client;
        if (c == null || !online) { toast("Hubungkan ke VPS dahulu."); return; }
        complete(c, c.request(method, params), success, error -> {
            loading = false; toast(error); updateConnection();
        });
    }
    private void complete(RpcClient c, CompletableFuture<JSONObject> f, Consumer<JSONObject> ok, Consumer<String> fail) {
        f.whenComplete((result, error) -> runOnUiThread(() -> {
            if (client != c || !foreground) return;
            if (error == null) ok.accept(result);
            else fail.accept(error.getCause() == null ? error.getMessage() : error.getCause().getMessage());
        }));
    }
    private void refreshSessions() {
        request("session.list", json("limit", 80), result -> {
            sessions = result.optJSONArray("sessions"); if (sessions == null) sessions = new JSONArray();
            if (screen.equals("list")) showList();
        });
    }
    private void openSession(String storedId) {
        if (loading) return;
        if (!online) { toast("Hubungkan ke VPS dahulu."); return; }
        if (chat.busy && !chat.id.isEmpty()) {
            new AlertDialog.Builder(this).setTitle("Pindah percakapan?")
                .setMessage("Agent masih bekerja. Mengganti percakapan akan menghentikan jawaban yang aktif.")
                .setNegativeButton("Batal", null).setPositiveButton("Hentikan & pindah", (d, w) -> {
                    chat.busy = false; openSession(storedId);
                }).show();
            return;
        }
        loading = true;
        String old = chat.id;
        if (!old.isEmpty()) request("session.close", json("session_id", old), ignored -> {});
        chat = new ChatState();
        if (!storedId.equals(restoreId)) draft = "";
        restoreId = "";
        request("session.create", storedId.isEmpty() ? json("platform", "android") : json("resume", storedId, "platform", "android"), info -> {
            chat.info(info);
            request("session.history", json("session_id", chat.id), history -> {
                JSONArray rows = history.optJSONArray("messages"); chat.history(rows == null ? new JSONArray() : rows);
                loading = false; showChat(); refreshSessions();
            });
        });
    }
    private void reattach() {
        loading = true;
        RpcClient c = client;
        complete(c, c.request("session.attach", json("session_id", chat.id, "last_seq", chat.lastSeq)), result -> {
            chat.info(result.optJSONObject("session") == null ? json() : result.optJSONObject("session"));
            if (result.optBoolean("complete")) {
                JSONArray events = result.optJSONArray("events");
                if (events != null) for (int i = 0; i < events.length(); i++) chat.event(events.optJSONObject(i));
                chat.lastSeq = Math.max(chat.lastSeq, result.optLong("last_seq"));
                loading = false; scheduleMessages(); updateConnection();
                if (chat.messages.stream().anyMatch(m -> m.pending)) {
                    request("session.history", json("session_id", chat.id), history -> {
                        chat.history(history.optJSONArray("messages") == null ? new JSONArray() : history.optJSONArray("messages"));
                        scheduleMessages();
                    });
                }
            } else request("session.history", json("session_id", chat.id), history -> {
                chat.history(history.optJSONArray("messages") == null ? new JSONArray() : history.optJSONArray("messages"));
                chat.lastSeq = result.optLong("last_seq"); loading = false; scheduleMessages(); updateConnection();
            });
        }, error -> {
            String stored = chat.storedId; chat = new ChatState(); loading = false;
            if (!stored.isEmpty()) { restoreId = stored; openSession(stored); }
            else { connection = "Sesi berakhir. Mulai percakapan baru."; showList(); }
        });
    }
    private void send() {
        if (!online || loading || chat.id.isEmpty()) return;
        if (chat.busy) { request("session.interrupt", json("session_id", chat.id), result -> {}); return; }
        String text = composer.getText().toString().trim();
        if (text.isEmpty()) return;
        composer.setText(""); draft = "";
        if (text.startsWith("/")) {
            request("slash.exec", json("session_id", chat.id, "command", text), result -> {
                String response = result.optString("text"); if (!response.isEmpty()) chat.notice(response);
                // Slash commands can replace history (/new, /undo, /retry).
                request("session.history", json("session_id", chat.id), history -> {
                    chat.history(history.optJSONArray("messages") == null ? new JSONArray() : history.optJSONArray("messages"));
                    if (!response.isEmpty()) chat.notice(response); scheduleMessages();
                });
            });
            return;
        }
        ChatState target = chat;
        ChatState.Message message = new ChatState.Message("user", text);
        message.pending = true;
        target.messages.add(message); target.busy = true; renderMessages();
        RpcClient c = client;
        complete(c, c.request("prompt.submit", json("session_id", target.id, "text", text)), result -> {
            message.pending = false; scheduleMessages();
        }, error -> {
            target.busy = false; target.messages.remove(message);
            target.notice("Pesan belum terkirim: " + error);
            if (chat == target && composer != null && composer.getText().length() == 0) composer.setText(text);
            scheduleMessages();
        });
    }
    private void showQuestion(RpcClient source, Object id, String method, JSONObject p) {
        if (!method.equals("approval.request") && !method.equals("clarify.request")) { source.reject(id); return; }
        hideKeyboard();
        AlertDialog.Builder builder = new AlertDialog.Builder(this);
        if (method.equals("approval.request")) {
            builder.setTitle("Izinkan tindakan di VPS?")
                .setMessage(p.optString("description") + "\n\n" + p.optString("command"))
                .setPositiveButton("Izinkan sekali", (d, w) -> source.answer(id, json("choice", "once")))
                .setNeutralButton("Selama sesi", (d, w) -> source.answer(id, json("choice", "session")))
                .setNegativeButton("Tolak", (d, w) -> source.answer(id, json("choice", "deny")))
                .setOnCancelListener(d -> source.answer(id, json("choice", "deny")));
        } else {
            EditText answer = input("Jawaban", false); answer.setSingleLine(false);
            LinearLayout wrap = column(); pad(wrap, 24, 8, 24, 8);
            JSONArray options = p.optJSONArray("choices");
            if (options != null && options.length() > 0) {
                StringBuilder choices = new StringBuilder();
                for (int i = 0; i < options.length(); i++) choices.append("• ").append(options.optString(i)).append('\n');
                wrap.addView(label(choices.toString(), 15, muted, false));
            }
            wrap.addView(answer);
            builder.setTitle(p.optString("question", "Pertanyaan dari agent")).setView(wrap)
                .setPositiveButton("Kirim", (d, w) -> source.answer(id, json("answer", answer.getText().toString())))
                .setNegativeButton("Batal", (d, w) -> source.answer(id, json("answer", "")))
                .setOnCancelListener(d -> source.answer(id, json("answer", "")));
        }
        AlertDialog dialog = builder.create();
        dialog.setOnDismissListener(d -> dialogs.remove(dialog)); dialogs.add(dialog); dialog.show();
    }

    // UI: native layout and controls, with a messaging-app visual hierarchy.
    private void scaffold() {
        connectionLabel = null; chatTitle = null; chatSubtitle = null; messageList = null; composer = null; transcript = null; sendButton = null;
        root = column(); root.setBackgroundColor(bg);
        // Target 35 enforces edge-to-edge: keep controls clear of system bars/keyboard.
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            v.setPadding(insets.getSystemWindowInsetLeft(), insets.getSystemWindowInsetTop(),
                insets.getSystemWindowInsetRight(), insets.getSystemWindowInsetBottom());
            return insets;
        });
        setContentView(root);
        root.requestApplyInsets();
    }
    private LinearLayout toolbar(String title, String subtitle, boolean back) {
        LinearLayout bar = row(); bar.setBackgroundColor(surface); pad(bar, 12, 10, 14, 10);
        if (back) bar.addView(icon("‹", "Kembali", v -> showList()), size(42, 48));
        else { TextView logo = avatar("ϟ", ACCENT, 42); bar.addView(logo, size(42, 42)); }
        LinearLayout names = column(); pad(names, 12, 0, 6, 0);
        TextView name = label(title, 20, ink, true); name.setMaxLines(1); name.setEllipsize(android.text.TextUtils.TruncateAt.END);
        chatTitle = name;
        names.addView(name);
        chatSubtitle = label(subtitle, 12, muted, false);
        chatSubtitle.setMaxLines(1); chatSubtitle.setEllipsize(android.text.TextUtils.TruncateAt.END); names.addView(chatSubtitle);
        bar.addView(names, new LinearLayout.LayoutParams(0, -2, 1));
        bar.addView(icon("⚙", "Pengaturan server", v -> showSettings()), size(44, 48));
        root.addView(bar); divider(root);
        return bar;
    }
    private void connectionBanner() {
        connectionLabel = label("", 12, muted, false); pad(connectionLabel, 20, 10, 20, 10);
        connectionLabel.setMaxLines(2); connectionLabel.setEllipsize(android.text.TextUtils.TruncateAt.END);
        connectionLabel.setOnClickListener(v -> { if (unauthorized) showSettings(); else if (!online) connect(); });
        root.addView(connectionLabel);
        updateConnection();
    }
    private void updateConnection() {
        if (screen.equals("chat") && chatTitle != null) chatTitle.setText(chat.title);
        if (connectionLabel != null) {
            connectionLabel.setText(getString(R.string.connection_status, online ? "● " : "○ ", connection,
                online ? "" : "  ·  ketuk untuk mencoba"));
            connectionLabel.setTextColor(online ? (dark ? 0xff4fb8b1 : 0xff0b6e69) : muted);
        }
        if (screen.equals("chat") && chatSubtitle != null) chatSubtitle.setText(
            !online ? connection : chat.busy ? "sedang menulis…" : (chat.model.isEmpty() ? "Agent di VPS" : chat.model + " · online"));
        if (sendButton != null) { sendButton.setText(chat.busy ? "■" : "↑"); sendButton.setAlpha(online && !loading ? 1f : .4f); }
    }
    private void showList() {
        screen = "list"; hideKeyboard(); scaffold();
        toolbar("c-lite AI", "Ruang kerja AI, di genggaman", false); connectionBanner();
        LinearLayout section = row(); pad(section, 20, 12, 16, 12);
        section.addView(label("Percakapan", 22, ink, true), new LinearLayout.LayoutParams(0, -2, 1));
        section.addView(pill("＋  Chat baru", v -> openSession("")));
        root.addView(section);
        ScrollView scroll = new ScrollView(this); scroll.setFillViewport(true);
        body = column(); body.setBackgroundColor(surface); scroll.addView(body);
        root.addView(scroll, new LinearLayout.LayoutParams(-1, 0, 1));
        if (!chat.id.isEmpty()) addSessionRow(chat.title, chat.busy ? "Agent sedang menjawab…" : "Lanjutkan percakapan aktif", chat.model, true,
            () -> showChat());
        for (int i = 0; i < sessions.length(); i++) {
            JSONObject entry = sessions.optJSONObject(i); if (entry == null) continue;
            String id = entry.optString("id"); if (id.equals(chat.storedId) && !chat.id.isEmpty()) continue;
            String title = entry.optString("title");
            addSessionRow(title.trim().isEmpty() ? "Percakapan tanpa judul" : title,
                entry.optInt("message_count") + " pesan · " + entry.optString("model"),
                date(entry.optLong("last_activity_at", entry.optLong("started_at"))), false, () -> openSession(id));
        }
        if (sessions.length() == 0 && chat.id.isEmpty()) {
            LinearLayout empty = column(); empty.setGravity(Gravity.CENTER); pad(empty, 32, 70, 32, 48);
            empty.addView(avatar("ϟ", ACCENT, 80), size(80, 80));
            TextView title = label("Ide besar dimulai\ndari satu pesan.", 25, ink, true); title.setGravity(Gravity.CENTER); pad(title, 0, 24, 0, 12); empty.addView(title);
            TextView hint = label("Mulai percakapan dengan agent di VPS lo.\nRiwayat percakapan tetap tersimpan di server.", 14, muted, false); hint.setGravity(Gravity.CENTER); hint.setLineSpacing(dp(4), 1); empty.addView(hint);
            body.addView(empty);
        }
        TextView footer = label("SERVER PRIBADI  ·  KONEKSI TERENKRIPSI", 10, muted, true); footer.setGravity(Gravity.CENTER); pad(footer, 12, 14, 12, 14); root.addView(footer);
    }
    private void addSessionRow(String title, String preview, String time, boolean current, Runnable click) {
        LinearLayout item = row(); pad(item, 20, 16, 20, 16); item.setGravity(Gravity.CENTER_VERTICAL);
        item.setBackground(selectable());
        item.addView(avatar(current ? "ϟ" : title.substring(0, 1).toUpperCase(java.util.Locale.ROOT), current ? ACCENT : (dark ? 0xff4a4843 : 0xff8a867d), 50), size(50, 50));
        LinearLayout text = column(); pad(text, 14, 0, 12, 0);
        TextView name = label(title, 16, ink, true); name.setSingleLine(); name.setEllipsize(android.text.TextUtils.TruncateAt.END); text.addView(name);
        TextView desc = label(preview, 13, muted, false); desc.setSingleLine(); desc.setEllipsize(android.text.TextUtils.TruncateAt.END); pad(desc, 0, 5, 0, 0); text.addView(desc);
        item.addView(text, new LinearLayout.LayoutParams(0, -2, 1));
        TextView stamp = label(current ? "AKTIF" : time, 10, current ? ACCENT : muted, current); item.addView(stamp);
        item.setOnClickListener(v -> click.run()); body.addView(item); divider(body);
    }
    private void showChat() {
        screen = "chat"; scaffold(); toolbar(chat.title, "", true); connectionBanner();
        transcript = new ScrollView(this); transcript.setFillViewport(true);
        messageList = column(); pad(messageList, 14, 18, 14, 18); transcript.addView(messageList);
        root.addView(transcript, new LinearLayout.LayoutParams(-1, 0, 1));
        LinearLayout compose = new LinearLayout(this) {
            @Override protected void onMeasure(int widthSpec, int heightSpec) {
                if (composer != null && View.MeasureSpec.getMode(heightSpec) != View.MeasureSpec.UNSPECIFIED) {
                    // Reserve space for the transcript, including in landscape / above the keyboard.
                    int available = View.MeasureSpec.getSize(heightSpec);
                    for (int i = 0; i < root.getChildCount(); i++) {
                        View sibling = root.getChildAt(i);
                        if (sibling == this) break;
                        if (sibling != transcript && sibling.getVisibility() != View.GONE) {
                            LinearLayout.LayoutParams p = (LinearLayout.LayoutParams) sibling.getLayoutParams();
                            available -= sibling.getMeasuredHeight() + p.topMargin + p.bottomMargin;
                        }
                    }
                    int lines = (available / 2 - dp(44)) / Math.max(1, composer.getLineHeight());
                    int limit = Math.max(1, Math.min(5, lines));
                    if (composer.getMaxLines() != limit) composer.setMaxLines(limit);
                }
                super.onMeasure(widthSpec, heightSpec);
            }
        };
        compose.setOrientation(LinearLayout.HORIZONTAL); compose.setBackgroundColor(surface); pad(compose, 12, 10, 12, 10); compose.setGravity(Gravity.BOTTOM);
        composer = input("Pesan ke c-lite AI…", false); composer.setSingleLine(false); composer.setMaxLines(5);
        composer.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE | InputType.TYPE_TEXT_FLAG_CAP_SENTENCES);
        composer.setText(draft); composer.setBackground(round(bg, 24)); pad(composer, 16, 12, 16, 12);
        composer.setTextSize(15);
        composer.addTextChangedListener(new TextWatcher() {
            public void beforeTextChanged(CharSequence s, int st, int count, int after) {}
            public void onTextChanged(CharSequence s, int st, int before, int count) { draft = s.toString(); }
            public void afterTextChanged(Editable s) {}
        });
        compose.addView(composer, new LinearLayout.LayoutParams(0, -2, 1));
        sendButton = icon("↑", "Kirim pesan atau hentikan jawaban", v -> send()); sendButton.setTextColor(Color.WHITE);
        sendButton.setBackground(round(ACCENT, 25));
        LinearLayout.LayoutParams sendParams = size(48, 48); sendParams.setMargins(dp(8), 0, 0, 0); compose.addView(sendButton, sendParams);
        divider(root); root.addView(compose); renderMessages();
    }
    private void scheduleMessages() {
        if (redrawPending) return;
        redrawPending = true;
        main.postDelayed(() -> { redrawPending = false; if (screen.equals("chat")) renderMessages(); }, 65);
    }
    private void renderMessages() {
        updateConnection(); if (messageList == null || transcript == null) return;
        boolean atEnd = transcript.getChildAt(0).getHeight() - transcript.getHeight() - transcript.getScrollY() < dp(100);
        messageList.removeAllViews();
        if (chat.messages.isEmpty()) {
            TextView intro = label("RUANG PERCAKAPAN PRIBADI", 10, muted, true); intro.setGravity(Gravity.CENTER); pad(intro, 0, 12, 0, 26); messageList.addView(intro);
            TextView empty = label("Mau mengerjakan apa hari ini?\nKirim pesan untuk mulai.", 15, muted, false);
            empty.setGravity(Gravity.CENTER); empty.setLineSpacing(dp(6), 1); messageList.addView(empty);
        } else for (ChatState.Message m : chat.messages) bubble(m, false);
        if (chat.busy) {
            TextView typing = label("● ● ●   Agent sedang bekerja", 12, ACCENT, false); pad(typing, 10, 10, 0, 8); messageList.addView(typing);
        }
        if (atEnd) transcript.post(() -> { if (transcript != null) transcript.fullScroll(View.FOCUS_DOWN); });
    }
    private void bubble(ChatState.Message message, boolean welcome) {
        boolean user = message.role.equals("user"), note = message.role.equals("notice"), tool = message.role.equals("tool");
        FrameLayout lane = new FrameLayout(this);
        LinearLayout card = new LinearLayout(this) {
            @Override protected void onMeasure(int widthSpec, int heightSpec) {
                // Measure against this window's actual content width, including split-screen/insets.
                int width = Math.min(View.MeasureSpec.getSize(widthSpec), dp(480));
                super.onMeasure(View.MeasureSpec.makeMeasureSpec(width, View.MeasureSpec.EXACTLY), heightSpec);
            }
        };
        card.setOrientation(LinearLayout.VERTICAL); card.setBackground(round(note ? bg : user ? outgoing : incoming, 17)); pad(card, 14, 11, 14, 10);
        if (!user) { TextView who = label(welcome ? "c-lite AI · siap terhubung" : tool ? "AKTIVITAS TOOL" : note ? "INFO" : "c-lite AI", 10, tool || note ? muted : ACCENT, true); pad(who, 0, 0, 0, 6); card.addView(who); }
        TextView text = label(message.text + (message.streaming ? " ▍" : ""), tool ? 12 : 15, note ? muted : ink, false);
        text.setTextIsSelectable(true); text.setLineSpacing(dp(3), 1);
        if (tool) { text.setTypeface(Typeface.MONOSPACE); text.setMaxLines(14); }
        card.addView(text);
        if (user) { TextView sent = label(message.pending ? "menunggu konfirmasi…" : "terkirim ✓", 10, muted, false); sent.setGravity(Gravity.END); pad(sent, 0, 5, 0, 0); card.addView(sent); }
        FrameLayout.LayoutParams p = new FrameLayout.LayoutParams(-1, -2, user ? Gravity.END : Gravity.START);
        p.setMargins(user ? dp(28) : 0, 0, user ? 0 : dp(16), dp(10)); lane.addView(card, p); messageList.addView(lane);
    }
    private void showSettings() {
        screen = "settings"; hideKeyboard(); scaffold();
        toolbar("Pengaturan", "Koneksi ke server pribadi", !store.address().isEmpty());
        ScrollView scroll = new ScrollView(this); LinearLayout form = column(); pad(form, 24, 30, 24, 28); scroll.addView(form);
        root.addView(scroll, new LinearLayout.LayoutParams(-1, 0, 1));
        form.addView(avatar("ϟ", ACCENT, 68), size(68, 68));
        TextView title = label("Agent lo.\nServer lo.", 32, ink, true); pad(title, 0, 22, 0, 12); form.addView(title);
        TextView detail = label("Hubungkan c-lite AI ke backend C-lite di VPS. Model, tool, dan riwayat berjalan di server lo.", 15, muted, false); detail.setLineSpacing(dp(4), 1); form.addView(detail);
        TextView urlLabel = label("ALAMAT SERVER", 11, muted, true); pad(urlLabel, 0, 30, 0, 8); form.addView(urlLabel);
        EditText url = input("https://clite.domainlo.com", false); url.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI); url.setText(store.address()); form.addView(url);
        TextView tokenLabel = label("TOKEN AKSES", 11, muted, true); pad(tokenLabel, 0, 22, 0, 8); form.addView(tokenLabel);
        EditText token = input(store.address().isEmpty() ? "Token dari backend C-lite" : "Kosongkan untuk memakai token tersimpan", true); form.addView(token);
        TextView help = label("Token disimpan terenkripsi di Android Keystore. API key model tetap di VPS.", 12, muted, false); pad(help, 0, 12, 0, 24); form.addView(help);
        TextView save = pill("Simpan & hubungkan  →", null); save.setGravity(Gravity.CENTER); pad(save, 20, 16, 20, 16); form.addView(save, new LinearLayout.LayoutParams(-1, -2));
        save.setOnClickListener(v -> {
            try {
                String address = url.getText().toString().trim(); RpcClient.endpoint(address, BuildConfig.DEBUG);
                String value = token.getText().toString().trim();
                if (value.isEmpty()) {
                    if (!address.equals(store.address())) throw new IllegalArgumentException("Isi token untuk alamat server yang baru.");
                    value = store.token();
                }
                if (value.isEmpty() || value.contains("\n") || value.contains("\r")) throw new IllegalArgumentException("Isi token akses yang valid.");
                store.save(address, value);
                disconnect(); chat = new ChatState(); sessions = new JSONArray(); draft = ""; restoreId = "";
                unauthorized = false; attempts = 0; hideKeyboard(); showList(); connect();
            } catch (IllegalArgumentException e) { toast(e.getMessage()); }
            catch (Exception e) { toast("Tidak dapat membaca/menyimpan token. Hapus koneksi lalu masukkan ulang."); }
        });
        if (!store.address().isEmpty()) {
            TextView forget = label("Hapus koneksi dari perangkat", 14, 0xffc2453b, true); forget.setGravity(Gravity.CENTER); pad(forget, 0, 24, 0, 18); form.addView(forget);
            forget.setOnClickListener(v -> new AlertDialog.Builder(this).setTitle("Hapus koneksi?")
                .setMessage("Token di perangkat dihapus. Riwayat di VPS tetap tersimpan.")
                .setNegativeButton("Batal", null).setPositiveButton("Hapus", (d, w) -> {
                    main.removeCallbacks(retry); disconnect(); store.clear(); chat = new ChatState(); sessions = new JSONArray(); draft = ""; restoreId = ""; showSettings();
                }).show());
        }
        TextView version = label("c-lite AI  /  Android " + BuildConfig.VERSION_NAME + "\nKoneksi hanya aktif saat aplikasi dibuka.", 11, muted, false); pad(version, 0, 30, 0, 0); form.addView(version);
    }
    private int dp(float v) { return (int)(v * getResources().getDisplayMetrics().density + .5f); }
    private LinearLayout column() { LinearLayout l = new LinearLayout(this); l.setOrientation(LinearLayout.VERTICAL); return l; }
    private LinearLayout row() { LinearLayout l = new LinearLayout(this); l.setOrientation(LinearLayout.HORIZONTAL); l.setGravity(Gravity.CENTER_VERTICAL); return l; }
    private LinearLayout.LayoutParams size(int w, int h) { return new LinearLayout.LayoutParams(dp(w), dp(h)); }
    private void pad(View v, int l, int t, int r, int b) { v.setPadding(dp(l), dp(t), dp(r), dp(b)); }
    private TextView label(String text, int sp, int color, boolean bold) {
        TextView t = new TextView(this); t.setText(text); t.setTextSize(sp); t.setTextColor(color);
        if (bold) t.setTypeface(Typeface.create("sans-serif-medium", Typeface.NORMAL)); return t;
    }
    private TextView avatar(String text, int color, int size) {
        TextView v = label(text, size > 60 ? 38 : 23, Color.WHITE, true);
        // Decorative glyphs stay inside their fixed-size circles; reading text still uses sp.
        v.setTextSize(android.util.TypedValue.COMPLEX_UNIT_DIP, size > 60 ? 38 : 23);
        v.setGravity(Gravity.CENTER); v.setBackground(round(color, size / 2f)); return v;
    }
    private TextView icon(String glyph, String description, View.OnClickListener click) {
        TextView v = label(glyph, 28, ink, false);
        v.setTextSize(android.util.TypedValue.COMPLEX_UNIT_DIP, 28);
        v.setGravity(Gravity.CENTER); v.setContentDescription(description); v.setBackground(selectable()); v.setOnClickListener(click); return v;
    }
    private TextView pill(String text, View.OnClickListener click) {
        TextView v = label(text, 13, Color.WHITE, true); v.setBackground(round(ACCENT, 24)); pad(v, 16, 11, 16, 11); v.setOnClickListener(click); return v;
    }
    private GradientDrawable round(int color, float radius) {
        GradientDrawable shape = new GradientDrawable(); shape.setColor(color); shape.setCornerRadius(dp(radius)); return shape;
    }
    private android.graphics.drawable.Drawable selectable() {
        android.util.TypedValue val = new android.util.TypedValue(); getTheme().resolveAttribute(android.R.attr.selectableItemBackground, val, true); return getDrawable(val.resourceId);
    }
    private EditText input(String hint, boolean password) {
        EditText edit = new EditText(this); edit.setTextColor(ink); edit.setHintTextColor(muted); edit.setHint(hint); edit.setTextSize(14); edit.setSingleLine(true);
        edit.setInputType(InputType.TYPE_CLASS_TEXT | (password ? InputType.TYPE_TEXT_VARIATION_PASSWORD : InputType.TYPE_TEXT_VARIATION_NORMAL));
        edit.setTypeface(Typeface.create("sans-serif", Typeface.NORMAL));
        edit.setBackground(round(surface, 12)); pad(edit, 14, 15, 14, 15);
        edit.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS); return edit;
    }
    private void divider(LinearLayout parent) { View d = new View(this); d.setBackgroundColor(line); parent.addView(d, new LinearLayout.LayoutParams(-1, dp(1))); }
    private void toast(String message) { Toast.makeText(this, message == null ? "Permintaan gagal" : message, Toast.LENGTH_LONG).show(); }
    private void hideKeyboard() {
        View focused = getCurrentFocus(); if (focused != null) ((InputMethodManager)getSystemService(Context.INPUT_METHOD_SERVICE)).hideSoftInputFromWindow(focused.getWindowToken(), 0);
    }
    private String date(long timestamp) {
        if (timestamp == 0) return "";
        return new java.text.SimpleDateFormat("dd MMM", java.util.Locale.getDefault()).format(new java.util.Date(timestamp * 1000));
    }
}
