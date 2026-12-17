package ai.clite.android;

import android.app.Activity;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.view.View;
import android.view.ViewGroup;
import android.widget.EditText;
import android.widget.TextView;
import java.io.File;
import java.io.FileOutputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import org.json.JSONArray;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.android.controller.ActivityController;
import org.robolectric.annotation.Config;
import org.robolectric.annotation.GraphicsMode;
import org.robolectric.shadows.ShadowToast;
import static org.junit.Assert.*;
import static ai.clite.android.RpcClient.json;

@RunWith(org.robolectric.RobolectricTestRunner.class)
@Config(sdk = 35, qualifiers = "w400dp-h850dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
public class MainActivityTest {
    @Test public void firstLaunchShowsServerSetupAndRejectsInsecureVps() throws Exception {
        try (ActivityController<MainActivity> controller = Robolectric.buildActivity(MainActivity.class).setup().visible()) {
            MainActivity app = controller.get();
            assertNotNull(find(app.getWindow().getDecorView(), "Agent lo.\nServer lo."));
            ViewGroup root = (ViewGroup) app.findViewById(android.R.id.content);
            java.util.List<EditText> edits = new java.util.ArrayList<>(); collectEdits(root, edits);
            edits.get(0).setText("http://example.com"); edits.get(1).setText("test-token");
            find(root, "Simpan & hubungkan  →").performClick();
            assertEquals("Gunakan HTTPS untuk koneksi ke VPS.", ShadowToast.getTextOfLatestToast());
            assertEquals("", app.getSharedPreferences("connection", Context.MODE_PRIVATE).getString("address", ""));
            edits.get(0).setText("https://clite.domainlo.com"); edits.get(1).setText("");
            screenshot(app, "setup-light");
        }
    }
    @Test public void chatRendersBothSidesAndStreamingControls() throws Exception {
        try (ActivityController<MainActivity> controller = Robolectric.buildActivity(MainActivity.class).setup().visible()) {
            MainActivity app = controller.get();
            ChatState chat = new ChatState(); chat.title = "Rencana hari ini"; chat.model = "Model di VPS"; chat.id = "demo";
            chat.messages.add(new ChatState.Message("user", "Bantu gue susun rencana kerja hari ini."));
            chat.messages.add(new ChatState.Message("assistant", "Siap. Kita mulai dari tiga prioritas utama:\n\n1. Selesaikan tugas paling penting\n2. Sisihkan waktu untuk review\n3. Tutup hari dengan progres yang jelas\n\nApa yang ingin lo kerjakan dulu?"));
            chat.messages.add(new ChatState.Message("user", "Cek catatan proyek gue dulu."));
            chat.messages.add(new ChatState.Message("tool", "read_file · selesai\nCatatan proyek berhasil dibaca."));
            ChatState.Message stream = new ChatState.Message("assistant", "Dari catatan lo, prioritas pertama adalah"); stream.streaming = true; chat.messages.add(stream); chat.busy = true;
            set(app, "chat", chat); set(app, "online", true); set(app, "connection", "Terhubung ke VPS");
            invoke(app, "showChat");
            assertNotNull(find(app.getWindow().getDecorView(), "Rencana hari ini"));
            assertNotNull(find(app.getWindow().getDecorView(), "■"));
            screenshot(app, "chat-light");
            set(app, "sessions", new JSONArray().put(json("id", "stored-2", "title", "Review desain Android", "message_count", 12, "model", "Model di VPS", "started_at", 1762128000))
                .put(json("id", "stored-3", "title", "Ide buat proyek baru", "message_count", 8, "model", "Model di VPS", "started_at", 1762041600)));
            invoke(app, "showList"); screenshot(app, "sessions-light");
        }
    }
    @Test @Config(qualifiers = "w400dp-h850dp-night-mdpi") public void nightThemeRendersSetup() throws Exception {
        try (ActivityController<MainActivity> controller = Robolectric.buildActivity(MainActivity.class).setup().visible()) {
            screenshot(controller.get(), "setup-dark");
        }
    }
    private static void set(Object target, String name, Object value) throws Exception { Field f = target.getClass().getDeclaredField(name); f.setAccessible(true); f.set(target, value); }
    private static void invoke(Object target, String name) throws Exception { Method m = target.getClass().getDeclaredMethod(name); m.setAccessible(true); m.invoke(target); }
    private static TextView find(View view, String text) {
        if (view instanceof TextView && ((TextView)view).getText().toString().equals(text)) return (TextView)view;
        if (view instanceof ViewGroup) { ViewGroup group = (ViewGroup)view; for (int i = 0; i < group.getChildCount(); i++) { TextView found = find(group.getChildAt(i), text); if (found != null) return found; } }
        return null;
    }
    private static void collectEdits(View view, java.util.List<EditText> edits) {
        if (view instanceof EditText) edits.add((EditText)view);
        if (view instanceof ViewGroup) { ViewGroup group = (ViewGroup)view; for (int i = 0; i < group.getChildCount(); i++) collectEdits(group.getChildAt(i), edits); }
    }
    private static void screenshot(Activity activity, String name) throws Exception {
        View view = activity.getWindow().getDecorView();
        int w = 400, h = 850;
        view.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY)); view.layout(0, 0, w, h);
        Bitmap bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888); view.draw(new Canvas(bitmap));
        File directory = new File("build/screenshots"); assertTrue(directory.isDirectory() || directory.mkdirs());
        try (FileOutputStream out = new FileOutputStream(new File(directory, name + ".png"))) { assertTrue(bitmap.compress(Bitmap.CompressFormat.PNG, 100, out)); }
    }
}
