package ai.clite.android;

import org.junit.Test;
import org.json.JSONArray;
import static org.junit.Assert.*;
import static ai.clite.android.RpcClient.json;

public class ChatStateTest {
    @Test public void streamedAnswerSettlesAndDuplicateReplayIsIgnored() {
        ChatState s = new ChatState();
        s.event(json("type", "turn.start", "seq", 1, "payload", json()));
        s.event(json("type", "message.delta", "seq", 2, "payload", json("text", "Hello ")));
        s.event(json("type", "message.delta", "seq", 3, "payload", json("text", "world")));
        s.event(json("type", "message.delta", "seq", 3, "payload", json("text", "world")));
        assertEquals("Hello world", s.messages.get(0).text);
        assertTrue(s.busy);
        s.event(json("type", "message.complete", "seq", 4, "payload", json("text", "Final answer")));
        s.event(json("type", "turn.complete", "seq", 5, "payload", json("interrupted", false)));
        assertEquals(1, s.messages.size()); assertEquals("Final answer", s.messages.get(0).text);
        assertFalse(s.busy); assertFalse(s.messages.get(0).streaming);
    }
    @Test public void toolResultAndInterruptedTurnAreVisible() {
        ChatState s = new ChatState();
        s.event(json("type", "tool.start", "seq", 1, "payload", json("call_id", "c1", "name", "read_file", "preview", "notes.md")));
        s.event(json("type", "tool.complete", "seq", 2, "payload", json("call_id", "c1", "name", "read_file", "failed", true, "result_preview", "Not found")));
        s.event(json("type", "turn.complete", "seq", 3, "payload", json("interrupted", true)));
        assertTrue(s.messages.get(0).text.contains("gagal"));
        assertTrue(s.messages.get(0).text.contains("Not found"));
        assertEquals("Jawaban dihentikan.", s.messages.get(1).text);
    }
    @Test public void historyReplacesInsteadOfAppending() {
        ChatState s = new ChatState(); s.notice("stale");
        s.history(new JSONArray().put(json("role", "user", "text", "Hi"))
            .put(json("role", "assistant", "text", "Hello"))
            .put(json("role", "tool", "tool_name", "read_file")));
        assertEquals(3, s.messages.size()); assertEquals("Hi", s.messages.get(0).text);
        assertEquals("tool", s.messages.get(2).role);
    }
}
