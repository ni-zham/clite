package ai.clite.android;

import java.util.ArrayList;
import java.util.List;
import org.json.JSONArray;
import org.json.JSONObject;

/** UI-independent transcript, including replay deduplication. */
final class ChatState {
    static final class Message {
        final String role;
        String text;
        String callId = "";
        boolean streaming;
        boolean pending;
        Message(String role, String text) { this.role = role; this.text = text; }
    }
    String id = "", storedId = "", title = "Percakapan baru", model = "";
    long lastSeq;
    boolean busy;
    final List<Message> messages = new ArrayList<>();

    void info(JSONObject info) {
        id = info.optString("session_id", id);
        storedId = info.optString("stored_session_id", storedId);
        String name = info.optString("title");
        if (!name.trim().isEmpty()) title = name;
        model = info.optString("model", model);
        busy = info.optBoolean("busy", busy);
    }
    void history(JSONArray history) {
        messages.clear();
        for (int i = 0; i < history.length(); i++) {
            JSONObject m = history.optJSONObject(i);
            if (m == null) continue;
            String role = m.optString("role"), text = m.optString("text");
            if (role.equals("tool")) messages.add(new Message("tool", m.optString("tool_name") + " · selesai"));
            else if ((role.equals("assistant") || role.equals("user")) && !text.isEmpty()) messages.add(new Message(role, text));
        }
    }
    void notice(String text) { messages.add(new Message("notice", text)); }
    void event(JSONObject event) {
        if (event == null) return;
        long seq = event.optLong("seq", 0);
        if (seq > 0 && seq <= lastSeq) return;
        lastSeq = Math.max(lastSeq, seq);
        JSONObject p = event.optJSONObject("payload");
        if (p == null) return;
        Message last = messages.isEmpty() ? null : messages.get(messages.size() - 1);
        switch (event.optString("type")) {
            case "session.info": info(p); break;
            case "turn.start": busy = true; break;
            case "message.delta":
                if (last == null || !last.role.equals("assistant") || !last.streaming) {
                    last = new Message("assistant", ""); last.streaming = true; messages.add(last);
                }
                last.text += p.optString("text"); break;
            case "message.complete":
                if (last != null && last.role.equals("assistant") && last.streaming) {
                    last.text = p.optString("text").isEmpty() ? last.text : p.optString("text");
                    last.streaming = false;
                } else if (!p.optString("text").isEmpty()) messages.add(new Message("assistant", p.optString("text")));
                break;
            case "tool.start":
                Message tool = new Message("tool", p.optString("name") + " · berjalan\n" + p.optString("preview"));
                tool.callId = p.optString("call_id"); messages.add(tool); break;
            case "tool.complete":
                for (Message m : messages) if (m.role.equals("tool") && m.callId.equals(p.optString("call_id")))
                    m.text = p.optString("name") + (p.optBoolean("failed") ? " · gagal" : " · selesai") + "\n" + p.optString("result_preview");
                break;
            case "error": notice(p.optString("message")); break;
            case "status.update": notice(p.optString("text")); break;
            case "turn.complete":
                busy = false;
                for (Message m : messages) m.streaming = false;
                if (p.optBoolean("interrupted")) notice("Jawaban dihentikan.");
                else if (!p.optString("error").isEmpty()) notice(p.optString("error"));
                break;
            default: break;
        }
    }
}
