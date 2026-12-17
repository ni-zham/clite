package ai.clite.android;

import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Insets;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.widget.EditText;
import android.widget.ScrollView;
import android.widget.TextView;
import java.io.File;
import java.io.FileOutputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RuntimeEnvironment;
import org.robolectric.android.controller.ActivityController;
import org.robolectric.annotation.Config;
import org.robolectric.annotation.GraphicsMode;
import static org.junit.Assert.*;

@RunWith(org.robolectric.RobolectricTestRunner.class)
@Config(sdk = 35, qualifiers = "w320dp-h568dp-mdpi")
@GraphicsMode(GraphicsMode.Mode.NATIVE)
public class ResponsiveLayoutTest {
    @Test public void smallPhone() throws Exception { checkScreens(320, 568, 1f, "small"); }
    @Test @Config(qualifiers = "w360dp-h640dp-mdpi")
    public void largerSystemFont() throws Exception { checkScreens(360, 640, 1.5f, "large-font"); }
    @Test @Config(qualifiers = "w640dp-h360dp-land-mdpi")
    public void landscape() throws Exception { checkScreens(640, 360, 1f, "landscape"); }
    @Test @Config(qualifiers = "w640dp-h360dp-land-mdpi")
    public void landscapeAtDoubleFontSize() throws Exception { checkScreens(640, 360, 2f, "landscape-large-font"); }
    @Test @Config(qualifiers = "w640dp-h640dp-mdpi")
    public void resizedWindow() throws Exception { checkScreens(360, 640, 1f, "resized-window"); }
    @Test @Config(qualifiers = "w360dp-h640dp-mdpi")
    public void keyboardSizedViewportWithLargeFont() throws Exception { checkScreens(360, 360, 1.5f, "keyboard-viewport"); }

    private void checkScreens(int width, int height, float fontScale, String suffix) throws Exception {
        RuntimeEnvironment.setFontScale(fontScale);
        try (ActivityController<MainActivity> controller = Robolectric.buildActivity(MainActivity.class).setup().visible()) {
            MainActivity app = controller.get();
            inspect(app, width, height, "settings-" + suffix);
            ChatState state = new ChatState(); state.id = "test";
            state.title = "Judul percakapan yang sangat panjang untuk menguji ukuran layar kecil";
            state.model = "provider/model-dengan-nama-panjang";
            state.messages.add(new ChatState.Message("user", "Pesan panjang " + "tanpaSpasi".repeat(18)));
            state.messages.add(new ChatState.Message("assistant", "Jawaban panjang yang harus membungkus teks secara otomatis.\n\n" + "Isi jawaban. ".repeat(20)));
            set(app, "chat", state); set(app, "online", true); set(app, "connection", "Terhubung ke VPS");
            invoke(app, "showChat");
            inspect(app, width, height, "chat-" + suffix);
            ScrollView transcript = (ScrollView) get(app, "transcript");
            assertTrue("Transcript must retain a usable viewport", transcript.getHeight() >= 48);
            EditText composer = (EditText) get(app, "composer");
            composer.setText("Draf panjang yang memakai beberapa baris. ".repeat(20));
            inspect(app, width, height, "draft-" + suffix);
            assertTrue("Typing must not push the transcript off-screen", transcript.getHeight() >= 48);
            View root = (View) get(app, "root");
            root.dispatchApplyWindowInsets(new WindowInsets.Builder().setSystemWindowInsets(Insets.of(24, 24, 24, 24)).build());
            inspect(app, width, height, "insets-" + suffix);
            assertTrue("System bars must not consume the transcript", transcript.getHeight() >= 48);
            invoke(app, "showList");
            inspect(app, width, height, "sessions-" + suffix);
        } finally { RuntimeEnvironment.setFontScale(1f); }
    }
    private void inspect(MainActivity app, int w, int h, String name) throws Exception {
        View decor = app.getWindow().getDecorView();
        decor.measure(View.MeasureSpec.makeMeasureSpec(w, View.MeasureSpec.EXACTLY), View.MeasureSpec.makeMeasureSpec(h, View.MeasureSpec.EXACTLY));
        decor.layout(0, 0, w, h);
        Bitmap bitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888); decor.draw(new Canvas(bitmap));
        File directory = new File("build/screenshots/responsive"); assertTrue(directory.isDirectory() || directory.mkdirs());
        try (FileOutputStream out = new FileOutputStream(new File(directory, name + ".png"))) { bitmap.compress(Bitmap.CompressFormat.PNG, 100, out); }
        bounds(decor);
    }
    private void bounds(View view) {
        if (view.getVisibility() != View.VISIBLE || view.getWidth() == 0 || view.getHeight() == 0) return;
        if (view instanceof TextView && !(view instanceof EditText)) {
            TextView text = (TextView)view;
            if (text.getLayout() != null) {
                int available = text.getHeight() - text.getCompoundPaddingTop() - text.getCompoundPaddingBottom();
                assertTrue("Clipped text: " + text.getText(), text.getLayout().getHeight() <= available + 1);
            }
        }
        if (!(view instanceof ViewGroup)) return;
        ViewGroup group = (ViewGroup)view;
        for (int i = 0; i < group.getChildCount(); i++) {
            View child = group.getChildAt(i); if (child.getVisibility() != View.VISIBLE) continue;
            assertTrue("Horizontal overflow: " + child.getClass().getSimpleName(), child.getLeft() >= 0 && child.getRight() <= group.getWidth());
            if (!(group instanceof ScrollView)) assertTrue("Vertical overflow: " + child.getClass().getSimpleName(), child.getTop() >= 0 && child.getBottom() <= group.getHeight());
            bounds(child);
        }
    }
    private static Object get(Object target, String name) throws Exception { Field f = target.getClass().getDeclaredField(name); f.setAccessible(true); return f.get(target); }
    private static void set(Object target, String name, Object value) throws Exception { Field f = target.getClass().getDeclaredField(name); f.setAccessible(true); f.set(target, value); }
    private static void invoke(Object target, String name) throws Exception { Method m = target.getClass().getDeclaredMethod(name); m.setAccessible(true); m.invoke(target); }
}
