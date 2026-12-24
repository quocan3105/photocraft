package io.quocan3105.craft.photocraft;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.AlertDialog;
import android.app.ApplicationExitInfo;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ComponentCallbacks2;
import android.content.ContentResolver;
import android.content.ContentUris;
import android.content.ContentValues;
import android.content.Intent;
import android.content.SharedPreferences;
import android.database.Cursor;
import android.net.Uri;
import android.os.Bundle;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.PowerManager;
import android.os.Process;
import android.os.SystemClock;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.system.ErrnoException;
import android.system.Os;
import android.system.OsConstants;
import android.view.Display;
import android.view.InputDevice;
import android.view.MotionEvent;
import android.view.WindowManager;
import android.webkit.MimeTypeMap;
import android.widget.Toast;

import androidx.core.view.WindowCompat;
import androidx.core.view.WindowInsetsCompat;
import androidx.core.view.WindowInsetsControllerCompat;

import com.google.androidgamesdk.GameActivity;
import com.google.androidgamesdk.gametextinput.State;

import java.io.File;
import java.io.FileDescriptor;
import java.io.FileInputStream;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InterruptedIOException;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Locale;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;

/**
 * The Android side of PhotoCraft. The app itself is the Rust library; this class only does what needs the Android
 * framework: the 120 Hz mode and full screen, the system document picker, and the mouse and S Pen input winit does not
 * forward. The two sides share no JNI of their own. They meet in the app's files folder:
 *
 * <ul>
 *   <li>{@code .pick_open}, {@code .pick_save}: Rust asks for the system picker.
 *   <li>{@code Outbox/}: Rust asks to copy a saved file to where the user picked it, or to open a link.
 *   <li>{@code Inbox/*.delivery}: the answers, and files other apps opened with this one.
 *   <li>a named pipe, whose path is in {@code CRAFT_INPUT_FIFO}: one text line for each mouse, S Pen or keyboard event.
 * </ul>
 *
 * The Rust side is {@code src/bridge.rs} and {@code src/input.rs}.
 */
public class MainActivity extends GameActivity {
    private static final int REQ_OPEN = 9201;
    private static final int REQ_SAVE = 9202;
    private static final long POLL_ACTIVE_MS = 120;
    private static final long POLL_IDLE_MS = 500;
    private static final long PEN_PALM_GRACE_MS = 250;
    private static final float HOVER_DEADZONE_PX = 0.6f;
    /** The folder under Download/ that receives exports with no place of their own. */
    private static final String PUBLIC_FOLDER = "PhotoCraft";

    static {
        System.loadLibrary("photocraft_android");
    }

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final ExecutorService io = Executors.newSingleThreadExecutor();
    private File root;
    private SharedPreferences links;
    private FileDescriptor pipe;
    private boolean polling;
    private int sequence;

    /** The pick on screen: its ticket and, for a save, the extension the app wants. */
    private String pickId = "";
    private String pickExtension = "";

    private boolean penDown;
    private boolean penHovering;
    private boolean penButton;
    private boolean dropFingers;
    private boolean mouseTap;
    private long lastPenMs;
    private float lastHoverX = Float.NaN;
    private float lastHoverY = Float.NaN;
    private float swipeX;
    private float swipeY;
    private String typed = "";
    private long activePollUntilMs;
    private int thermalStatus = PowerManager.THERMAL_STATUS_NONE;
    private PowerManager powerManager;
    private final PowerManager.OnThermalStatusChangedListener thermalListener = status ->
            handler.post(() -> onThermalStatus(status));

    // ---- life cycle ------------------------------------------------------------------------------------------------

    @Override
    protected void onCreate(Bundle state) {
        if (state != null) {
            pickId = state.getString("pickId", "");
            pickExtension = state.getString("pickExtension", "");
        }
        prepareFiles();
        // Starts the Rust thread, so the environment it reads must be complete before this.
        super.onCreate(state);
        powerManager = getSystemService(PowerManager.class);
        if (powerManager != null) {
            thermalStatus = powerManager.getCurrentThermalStatus();
            powerManager.addThermalStatusListener(thermalListener);
        }
        applyTabletChrome();
        applyRefreshRate();
        if (state == null) handleIntent(getIntent());
        handler.postDelayed(this::reportLastCrash, 1200);
    }

    @Override
    protected void onSaveInstanceState(Bundle state) {
        super.onSaveInstanceState(state);
        state.putString("pickId", pickId);
        state.putString("pickExtension", pickExtension);
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        handleIntent(intent);
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (powerManager != null) thermalStatus = powerManager.getCurrentThermalStatus();
        applyTabletChrome();
        applyRefreshRate();
        send("c " + thermalStatus);
        polling = true;
        activePollUntilMs = SystemClock.uptimeMillis() + 6000;
        handler.removeCallbacks(poll);
        handler.post(poll);
    }

    @Override
    public void onTrimMemory(int level) {
        super.onTrimMemory(level);
        if (level >= ComponentCallbacks2.TRIM_MEMORY_RUNNING_MODERATE || level == ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN) {
            send("r");
        }
    }

    @Override
    protected void onPause() {
        polling = false;
        handler.removeCallbacks(poll);
        serveOutbox();
        io.execute(this::mirrorExports);
        super.onPause();
    }

    @Override
    public void onMultiWindowModeChanged(boolean multiWindow, android.content.res.Configuration config) {
        super.onMultiWindowModeChanged(multiWindow, config);
        applyTabletChrome();
    }

    /**
     * winit runs one event loop per process and does not leave it when the activity goes, so a second activity in the same
     * process (after a move to a DeX display, say) would wait for it forever. The process ends with its activity instead;
     * the app's recovery files hold what was not saved.
     */
    @Override
    protected void onDestroy() {
        if (powerManager != null) {
            try {
                powerManager.removeThermalStatusListener(thermalListener);
            } catch (RuntimeException ignored) {
            }
        }
        io.shutdown();
        try {
            io.awaitTermination(4, TimeUnit.SECONDS);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
        Process.killProcess(Process.myPid());
        super.onDestroy();
    }

    // ---- window & thermal ------------------------------------------------------------------------------------------

    private void onThermalStatus(int status) {
        if (status == thermalStatus) return;
        thermalStatus = status;
        applyRefreshRate();
        send("c " + status);
    }

    /**
     * Picks 120 Hz while cool for crisp S Pen drawing, and steps smoothly to 60 Hz once Android reports
     * MODERATE+ thermal load so the tablet cools down instead of hitting harsh emergency throttling.
     */
    private void applyRefreshRate() {
        Display display = getDisplay();
        if (display == null) return;
        Display.Mode current = display.getMode();
        boolean cap60 = thermalStatus >= PowerManager.THERMAL_STATUS_MODERATE;
        Display.Mode best = current;
        for (Display.Mode mode : display.getSupportedModes()) {
            if (mode.getPhysicalWidth() != current.getPhysicalWidth()
                    || mode.getPhysicalHeight() != current.getPhysicalHeight()) continue;
            float hz = mode.getRefreshRate();
            float bestHz = best.getRefreshRate();
            if (cap60) {
                boolean fits = hz <= 62.0f && hz >= 55.0f;
                boolean bestFits = bestHz <= 62.0f && bestHz >= 55.0f;
                if ((fits && !bestFits) || (fits && hz > bestHz) || (!bestFits && hz < bestHz)) best = mode;
            } else if (hz > bestHz) {
                best = mode;
            }
        }
        WindowManager.LayoutParams attributes = getWindow().getAttributes();
        if (attributes.preferredDisplayModeId != best.getModeId()) {
            attributes.preferredDisplayModeId = best.getModeId();
            getWindow().setAttributes(attributes);
        }
    }

    /** Full screen on the tablet; an ordinary window with its bars in split screen and DeX. */
    private void applyTabletChrome() {
        WindowManager.LayoutParams attributes = getWindow().getAttributes();
        attributes.layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_ALWAYS;
        getWindow().setAttributes(attributes);
        WindowInsetsControllerCompat bars = WindowCompat.getInsetsController(getWindow(), getWindow().getDecorView());
        boolean windowed = isInMultiWindowMode();
        WindowCompat.setDecorFitsSystemWindows(getWindow(), windowed);
        if (windowed) {
            bars.show(WindowInsetsCompat.Type.systemBars());
        } else {
            bars.setSystemBarsBehavior(WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
            bars.hide(WindowInsetsCompat.Type.systemBars());
        }
    }

    // ---- what the Rust side reads at start -------------------------------------------------------------------------

    private void prepareFiles() {
        root = getExternalFilesDir(null);
        if (root == null) root = getFilesDir();
        for (String name : new String[] {"Documents", "Exports", "Inbox", "Outbox"}) {
            new File(root, name).mkdirs();
        }
        new File(root, ".pick_open").delete();
        new File(root, ".pick_save").delete();
        links = getSharedPreferences("document_links", MODE_PRIVATE);

        File config = new File(getFilesDir(), "config");
        config.mkdirs();
        setEnvironment("HOME", root);
        setEnvironment("TMPDIR", getCacheDir());
        setEnvironment("XDG_CACHE_HOME", getCacheDir());
        setEnvironment("XDG_CONFIG_HOME", config);
        setEnvironment("XDG_DATA_HOME", new File(getFilesDir(), "data"));

        File fifo = new File(getFilesDir(), "input.fifo");
        try {
            if (!fifo.exists()) Os.mkfifo(fifo.getAbsolutePath(), OsConstants.S_IRUSR | OsConstants.S_IWUSR);
            // Read and write, so opening does not wait for the reader and the pipe outlives a reader that restarts.
            pipe = Os.open(fifo.getAbsolutePath(), OsConstants.O_RDWR | OsConstants.O_NONBLOCK, 0);
            setEnvironment("CRAFT_INPUT_FIFO", fifo);
        } catch (ErrnoException e) {
            // Touch, pressure and the keyboard still reach the app through GameActivity.
            pipe = null;
        }
    }

    private static void setEnvironment(String name, File value) {
        try {
            Os.setenv(name, value.getAbsolutePath(), true);
        } catch (ErrnoException e) {
            android.util.Log.w("PhotoCraft", "setenv " + name, e);
        }
    }

    // ---- input -----------------------------------------------------------------------------------------------------

    /** Sends one line to the app; false when there is no pipe or it is full. */
    private boolean send(String line) {
        FileDescriptor fd = pipe;
        if (fd == null) return false;
        byte[] bytes = (line + "\n").getBytes(StandardCharsets.US_ASCII);
        try {
            return Os.write(fd, bytes, 0, bytes.length) == bytes.length;
        } catch (ErrnoException | InterruptedIOException e) {
            return false;
        }
    }

    /** GameActivity's one way into the app for touch, pen and mouse events, in the surface's own pixels. */
    @Override
    protected boolean processMotionEvent(MotionEvent event) {
        int tool = event.getToolType(0);
        if (tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_ERASER) {
            return penEvent(event, tool == MotionEvent.TOOL_TYPE_ERASER);
        }
        if (pipe != null && event.isFromSource(InputDevice.SOURCE_MOUSE)) {
            return mouseEvent(event);
        }
        // Reject accidental palm touches while the S Pen is touching, hovering, or just lifted (<250 ms).
        if (event.getActionMasked() == MotionEvent.ACTION_DOWN) {
            long now = SystemClock.uptimeMillis();
            dropFingers = penDown || penHovering || (now - lastPenMs) < PEN_PALM_GRACE_MS;
        }
        return dropFingers || super.processMotionEvent(event);
    }

    private final Runnable pointerGone = () -> {
        penHovering = false;
        lastHoverX = Float.NaN;
        lastHoverY = Float.NaN;
        send("x");
    };

    private boolean penEvent(MotionEvent event, boolean eraser) {
        // Samsung reports a contact made with the S Pen's button held as actions 211 (down) to 214 (cancel).
        int action = event.getAction();
        boolean samsung = action >= 211 && action <= 214;
        MotionEvent pen = event;
        if (samsung) {
            pen = MotionEvent.obtain(event);
            pen.setAction(new int[] {MotionEvent.ACTION_DOWN, MotionEvent.ACTION_UP, MotionEvent.ACTION_MOVE, MotionEvent.ACTION_CANCEL}[action - 211]);
        }
        boolean button = samsung || (event.getButtonState() & (MotionEvent.BUTTON_STYLUS_PRIMARY | MotionEvent.BUTTON_SECONDARY)) != 0;
        if (button != penButton) {
            penButton = button;
            send(button ? "b 1" : "b 0");
        }
        lastPenMs = SystemClock.uptimeMillis();
        switch (pen.getActionMasked()) {
            case MotionEvent.ACTION_HOVER_ENTER:
            case MotionEvent.ACTION_HOVER_MOVE:
                handler.removeCallbacks(pointerGone);
                penHovering = true;
                float hx = pen.getX();
                float hy = pen.getY();
                if (!Float.isNaN(lastHoverX)
                        && Math.abs(hx - lastHoverX) < HOVER_DEADZONE_PX
                        && Math.abs(hy - lastHoverY) < HOVER_DEADZONE_PX) {
                    return true;
                }
                lastHoverX = hx;
                lastHoverY = hy;
                send("h " + hx + " " + hy);
                return true;
            case MotionEvent.ACTION_HOVER_EXIT:
                // Sent before a contact as well as when the pen leaves: only a pen that does not land has left.
                handler.postDelayed(pointerGone, 80);
                return true;
            case MotionEvent.ACTION_DOWN:
                handler.removeCallbacks(pointerGone);
                penDown = true;
                penHovering = true;
                lastHoverX = pen.getX();
                lastHoverY = pen.getY();
                // Every sample as the digitizer makes it, not one a frame.
                mSurfaceView.requestUnbufferedDispatch(pen);
                sendPen(pen, eraser);
                break;
            case MotionEvent.ACTION_MOVE:
                sendPen(pen, eraser);
                break;
            case MotionEvent.ACTION_UP:
            case MotionEvent.ACTION_CANCEL:
                penDown = false;
                send("u");
                break;
            default:
                break;
        }
        boolean handled = super.processMotionEvent(pen);
        if (samsung) pen.recycle();
        return handled;
    }

    /** Pressure, tilt in degrees (W3C Pointer Events' tiltX and tiltY) and the eraser end. */
    private void sendPen(MotionEvent pen, boolean eraser) {
        double tilt = pen.getAxisValue(MotionEvent.AXIS_TILT);
        double turn = -pen.getOrientation();
        double tiltX = Math.toDegrees(Math.atan2(Math.sin(turn) * Math.sin(tilt), Math.cos(tilt)));
        double tiltY = Math.toDegrees(Math.atan2(Math.cos(turn) * Math.sin(tilt), Math.cos(tilt)));
        send("p " + pen.getPressure() + " " + (float) tiltX + " " + (float) tiltY + (eraser ? " 1" : " 0"));
    }

    private boolean mouseEvent(MotionEvent event) {
        float x = event.getX();
        float y = event.getY();
        int action = event.getActionMasked();
        int gesture = event.getClassification();
        if (gesture == MotionEvent.CLASSIFICATION_TWO_FINGER_SWIPE) {
            if (action == MotionEvent.ACTION_MOVE) send("s " + x + " " + y + " " + (x - swipeX) + " " + (y - swipeY));
            swipeX = x;
            swipeY = y;
            return true;
        }
        if (gesture == MotionEvent.CLASSIFICATION_PINCH) {
            if (action == MotionEvent.ACTION_MOVE) send("z " + event.getAxisValue(MotionEvent.AXIS_GESTURE_PINCH_SCALE_FACTOR));
            return true;
        }
        switch (action) {
            case MotionEvent.ACTION_SCROLL:
                send("w " + x + " " + y + " " + event.getAxisValue(MotionEvent.AXIS_HSCROLL)
                        + " " + event.getAxisValue(MotionEvent.AXIS_VSCROLL));
                return true;
            case MotionEvent.ACTION_HOVER_EXIT:
                handler.postDelayed(pointerGone, 80);
                return true;
            case MotionEvent.ACTION_UP:
            case MotionEvent.ACTION_CANCEL:
                mouseTap = false;
                send("m " + x + " " + y + " 0");
                return true;
            case MotionEvent.ACTION_DOWN:
                // A tap on a touchpad can come without a button.
                mouseTap = event.getButtonState() == 0;
                break;
            default:
                break;
        }
        handler.removeCallbacks(pointerGone);
        send("m " + x + " " + y + " " + (mouseTap ? MotionEvent.BUTTON_PRIMARY : event.getButtonState()));
        return true;
    }

    /** What the input method finds before its cursor, so its Backspace has something to take from a field with text. */
    private static final String PADDING = " ".repeat(32);

    /**
     * Text from an input method (the on-screen keyboard, or Vietnamese typing on the cover keyboard), which winit ignores:
     * the difference from the last state, as deleted characters and new text.
     */
    @Override
    public void stateChanged(State state, boolean dismissed) {
        String now = state.text == null ? "" : state.text;
        if (dismissed) {
            typed = now;
            return;
        }
        int same = 0;
        while (same < typed.length() && same < now.length() && typed.charAt(same) == now.charAt(same)) same++;
        if (same > 0 && Character.isHighSurrogate(now.charAt(same - 1))) same--;
        int deleted = typed.codePointCount(same, typed.length());
        if (deleted > 0) send("d " + deleted);
        sendText(now.substring(same));
        typed = now;
        boolean composing = state.composingRegionStart >= 0 && state.composingRegionEnd > state.composingRegionStart;
        if (!composing && (now.length() < PADDING.length() / 2 || now.length() > 4000)) handler.post(padText);
    }

    private final Runnable padText = () -> {
        typed = PADDING;
        setTextInputState(new State(PADDING, PADDING.length(), PADDING.length(), -1, -1));
    };

    @Override
    public void onSoftwareKeyboardVisibilityChanged(boolean visible) {
        super.onSoftwareKeyboardVisibilityChanged(visible);
        if (visible) handler.post(padText);
    }

    @Override
    public void onEditorAction(int action) {
        sendText("\n");
    }

    private void sendText(String text) {
        for (int i = 0; i < text.length(); ) {
            int end = Math.min(text.length(), i + 256);
            if (end < text.length() && Character.isHighSurrogate(text.charAt(end - 1))) end--;
            StringBuilder hex = new StringBuilder("t ");
            for (byte b : text.substring(i, end).getBytes(StandardCharsets.UTF_8)) hex.append(String.format(Locale.ROOT, "%02x", b & 0xff));
            send(hex.toString());
            i = end;
        }
    }

    // ---- requests from the app -------------------------------------------------------------------------------------

    private final Runnable poll = new Runnable() {
        @Override
        public void run() {
            if (!polling) return;
            boolean active = false;
            List<String> open = takeRequest(new File(root, ".pick_open"));
            if (open != null) {
                launchOpen(open);
                active = true;
            }
            List<String> save = takeRequest(new File(root, ".pick_save"));
            if (save != null) {
                launchSave(save);
                active = true;
            }
            if (serveOutbox()) active = true;
            long now = SystemClock.uptimeMillis();
            if (active) activePollUntilMs = now + 8000;
            long delay = now < activePollUntilMs ? POLL_ACTIVE_MS : POLL_IDLE_MS;
            handler.postDelayed(this, delay);
        }
    };

    /** The lines of a request file, which is deleted; null when there is none. */
    private static List<String> takeRequest(File file) {
        if (!file.isFile()) return null;
        String text = readText(file);
        file.delete();
        return text == null ? null : Arrays.asList(text.split("\n", -1));
    }

    private static String readText(File file) {
        try (InputStream in = new FileInputStream(file)) {
            byte[] bytes = new byte[(int) Math.min(file.length(), 1 << 20)];
            int length = 0;
            int read;
            while (length < bytes.length && (read = in.read(bytes, length, bytes.length - length)) > 0) length += read;
            return new String(bytes, 0, length, StandardCharsets.UTF_8);
        } catch (IOException e) {
            return null;
        }
    }

    private static String field(List<String> lines, int index) {
        return index < lines.size() ? lines.get(index) : "";
    }

    private void launchOpen(List<String> request) {
        pickId = field(request, 0);
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*")
                .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, !"one".equals(field(request, 1)));
        launch(intent, REQ_OPEN, "open");
    }

    private void launchSave(List<String> request) {
        pickId = field(request, 0);
        pickExtension = field(request, 2);
        Intent intent = new Intent(Intent.ACTION_CREATE_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("application/octet-stream")
                .putExtra(Intent.EXTRA_TITLE, safeName(field(request, 1)));
        launch(intent, REQ_SAVE, "save");
    }

    @SuppressWarnings("deprecation")
    private void launch(Intent intent, int code, String kind) {
        try {
            startActivityForResult(intent, code);
        } catch (ActivityNotFoundException e) {
            deliver(kind, pickId, Collections.emptyList(), "Không mở được trình chọn file của hệ thống");
        }
    }

    @Override
    @SuppressWarnings("deprecation")
    protected void onActivityResult(int code, int result, Intent data) {
        super.onActivityResult(code, result, data);
        if (code != REQ_OPEN && code != REQ_SAVE) return;
        String id = pickId;
        String kind = code == REQ_OPEN ? "open" : "save";
        List<Uri> uris = result == Activity.RESULT_OK ? uris(data) : Collections.emptyList();
        if (uris.isEmpty()) {
            deliver(kind, id, Collections.emptyList(), null);
            return;
        }
        for (Uri uri : uris) keepAccess(uri, data.getFlags());
        if (code == REQ_OPEN) {
            io.execute(() -> importAll("open", id, uris));
        } else {
            String extension = pickExtension;
            io.execute(() -> {
                File file = unique(new File(root, "Documents"), withExtension(displayName(uris.get(0)), extension));
                link(file, uris.get(0));
                deliver("save", id, Collections.singletonList(file.getAbsolutePath()), null);
            });
        }
    }

    private static List<Uri> uris(Intent data) {
        List<Uri> uris = new ArrayList<>();
        if (data == null) return uris;
        ClipData clip = data.getClipData();
        for (int i = 0; clip != null && i < clip.getItemCount(); i++) {
            Uri uri = clip.getItemAt(i).getUri();
            if (uri != null && !uris.contains(uri)) uris.add(uri);
        }
        if (uris.isEmpty() && data.getData() != null) uris.add(data.getData());
        return uris;
    }

    /** Files other apps open or share with this one. */
    @SuppressWarnings("deprecation")
    private void handleIntent(Intent intent) {
        if (intent == null) return;
        List<Uri> uris = new ArrayList<>();
        if (Intent.ACTION_VIEW.equals(intent.getAction()) || Intent.ACTION_EDIT.equals(intent.getAction())) {
            if (intent.getData() != null) uris.add(intent.getData());
        } else if (Intent.ACTION_SEND.equals(intent.getAction())) {
            Uri uri = intent.getParcelableExtra(Intent.EXTRA_STREAM);
            if (uri != null) uris.add(uri);
        } else if (Intent.ACTION_SEND_MULTIPLE.equals(intent.getAction())) {
            List<Uri> many = intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM);
            if (many != null) uris.addAll(many);
        }
        if (uris.isEmpty()) return;
        for (Uri uri : uris) keepAccess(uri, intent.getFlags());
        io.execute(() -> importAll("intent", "0", uris));
    }

    private void keepAccess(Uri uri, int flags) {
        int modes = flags & (Intent.FLAG_GRANT_READ_URI_PERMISSION | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        if ((flags & Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION) == 0 || modes == 0) return;
        try {
            getContentResolver().takePersistableUriPermission(uri, modes);
        } catch (SecurityException e) {
            // The grant lasts as long as this activity then.
        }
    }

    /** Copies picked documents into Documents/, each linked to where it came from, and tells the app their paths. */
    private void importAll(String kind, String id, List<Uri> uris) {
        List<String> paths = new ArrayList<>();
        String error = null;
        for (Uri uri : uris) {
            try {
                paths.add(importOne(uri).getAbsolutePath());
            } catch (IOException | RuntimeException e) {
                error = displayName(uri) + ": " + e.getMessage();
            }
        }
        deliver(kind, id, paths, error);
        if (error != null) toast("Không đọc được " + error);
    }

    private File importOne(Uri uri) throws IOException {
        // A document opened before keeps its copy's path (and its place in Open Recent), unless that copy holds
        // changes that never reached the original.
        String known = links.getString("path:" + uri, null);
        File target = known != null && !links.getBoolean("unsent:" + known, false) ? new File(known) : null;
        if (target == null) target = unique(new File(root, "Documents"), displayName(uri));
        File part = new File(new File(root, "Inbox"), "." + System.currentTimeMillis() + "-" + (++sequence) + ".part");
        try {
            try (InputStream in = getContentResolver().openInputStream(uri); OutputStream out = new FileOutputStream(part)) {
                if (in == null) throw new IOException("không có dữ liệu");
                copy(in, out);
            }
            if (!part.renameTo(target)) throw new IOException("không ghi được vào bộ nhớ của app");
        } finally {
            part.delete();
        }
        link(target, uri);
        return target;
    }

    private void link(File file, Uri uri) {
        links.edit()
                .putString("path:" + uri, file.getAbsolutePath())
                .putString("uri:" + file.getAbsolutePath(), uri.toString())
                .remove("unsent:" + file.getAbsolutePath())
                .apply();
    }

    /** Leaves an answer where the app looks for it, then wakes the app. */
    private void deliver(String kind, String id, List<String> paths, String error) {
        StringBuilder text = new StringBuilder(kind).append(' ').append(id).append('\n');
        for (String path : paths) text.append(path).append('\n');
        if (error != null) text.append('!').append(error.replace('\n', ' ')).append('\n');
        File inbox = new File(root, "Inbox");
        String name = System.currentTimeMillis() + "-" + (++sequence);
        File part = new File(inbox, "." + name + ".part");
        try (OutputStream out = new FileOutputStream(part)) {
            out.write(text.toString().getBytes(StandardCharsets.UTF_8));
        } catch (IOException e) {
            toast("Bộ nhớ của app đã đầy");
            return;
        }
        part.renameTo(new File(inbox, name + ".delivery"));
        send("f");
    }

    private boolean serveOutbox() {
        File[] requests = new File(root, "Outbox").listFiles((dir, name) -> !name.startsWith("."));
        if (requests == null || requests.length == 0) return false;
        Arrays.sort(requests);
        for (File request : requests) {
            List<String> lines = takeRequest(request);
            if (lines == null) continue;
            if ("url".equals(field(lines, 0))) {
                openUrl(field(lines, 1));
            } else if ("publish".equals(field(lines, 0))) {
                File file = new File(field(lines, 1));
                io.execute(() -> publish(file));
            }
        }
        io.execute(this::mirrorExports);
        return true;
    }

    private void openUrl(String url) {
        Uri uri = Uri.parse(url);
        String scheme = uri.getScheme();
        if (!"https".equals(scheme) && !"http".equals(scheme) && !"mailto".equals(scheme)) return;
        try {
            startActivity(new Intent(Intent.ACTION_VIEW, uri));
        } catch (ActivityNotFoundException e) {
            toast("Không có app nào mở được liên kết này");
        }
    }

    /** Copies a file the app saved to the document the user picked for it, or into Download/ when it has none. */
    private void publish(File file) {
        if (!file.isFile()) return;
        String path = file.getAbsolutePath();
        String uri = links.getString("uri:" + path, null);
        if (uri != null) {
            links.edit().putBoolean("unsent:" + path, true).apply();
            try (InputStream in = new FileInputStream(file);
                 OutputStream out = getContentResolver().openOutputStream(Uri.parse(uri), "wt")) {
                if (out == null) throw new IOException("không mở được để ghi");
                copy(in, out);
                out.flush();
                links.edit().remove("unsent:" + path).apply();
                return;
            } catch (IOException | RuntimeException e) {
                android.util.Log.w("PhotoCraft", "publish", e);
            }
        }
        boolean mirrored = mirror(file);
        if (uri != null) {
            toast(mirrored
                    ? "File gốc không cho ghi. Bản đã lưu nằm ở Download/" + PUBLIC_FOLDER + "/" + file.getName()
                    : "Không ghi được " + file.getName() + " ra ngoài app. Bản đã lưu vẫn còn trong app.");
        }
    }

    /** Copies what the app wrote into Exports/ since the last look (folders of exported layers, batches) to Download/. */
    private void mirrorExports() {
        mirrorFolder(new File(root, "Exports"));
    }

    private void mirrorFolder(File folder) {
        File[] files = folder.listFiles((dir, name) -> !name.startsWith("."));
        if (files == null) return;
        long settled = System.currentTimeMillis() - 1500;
        for (File file : files) {
            if (file.isDirectory()) mirrorFolder(file);
            else if (file.lastModified() < settled && file.lastModified() != links.getLong("mirrored:" + file, 0)) mirror(file);
        }
    }

    private boolean mirror(File file) {
        String relative = Environment.DIRECTORY_DOWNLOADS + "/" + PUBLIC_FOLDER + "/";
        String exports = new File(root, "Exports").getAbsolutePath() + "/";
        String parent = file.getParentFile() == null ? "" : file.getParentFile().getAbsolutePath() + "/";
        if (parent.startsWith(exports)) relative += parent.substring(exports.length());
        long modified = file.lastModified();
        ContentResolver resolver = getContentResolver();
        Uri target = null;
        boolean created = false;
        try {
            Uri downloads = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY);
            try (Cursor found = resolver.query(downloads, new String[] {MediaStore.Downloads._ID},
                    MediaStore.Downloads.DISPLAY_NAME + "=? AND " + MediaStore.Downloads.RELATIVE_PATH + "=?",
                    new String[] {file.getName(), relative}, null)) {
                if (found != null && found.moveToFirst()) target = ContentUris.withAppendedId(downloads, found.getLong(0));
            }
            if (target == null) {
                ContentValues values = new ContentValues();
                values.put(MediaStore.Downloads.DISPLAY_NAME, file.getName());
                values.put(MediaStore.Downloads.RELATIVE_PATH, relative);
                values.put(MediaStore.Downloads.MIME_TYPE, mimeType(file.getName()));
                target = resolver.insert(downloads, values);
                created = true;
            }
            if (target == null) return false;
            try (InputStream in = new FileInputStream(file); OutputStream out = resolver.openOutputStream(target, "wt")) {
                if (out == null) return false;
                copy(in, out);
            }
            links.edit().putLong("mirrored:" + file, modified).apply();
            return true;
        } catch (IOException | RuntimeException e) {
            android.util.Log.w("PhotoCraft", "mirror", e);
            if (created && target != null) resolver.delete(target, null, null);
            return false;
        }
    }

    // ---- names and bytes -------------------------------------------------------------------------------------------

    private static void copy(InputStream in, OutputStream out) throws IOException {
        byte[] buffer = new byte[1 << 18];
        int read;
        while ((read = in.read(buffer)) > 0) out.write(buffer, 0, read);
    }

    private static String mimeType(String name) {
        int dot = name.lastIndexOf('.');
        String type = dot < 0 ? null : MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
        return type == null ? "application/octet-stream" : type;
    }

    private String displayName(Uri uri) {
        String name = null;
        try (Cursor found = getContentResolver().query(uri, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (found != null && found.moveToFirst()) name = found.getString(0);
        } catch (RuntimeException e) {
            // A provider without names: the address says something.
        }
        if (name == null || name.trim().isEmpty()) name = uri.getLastPathSegment();
        name = safeName(name);
        if (name.indexOf('.') < 0) {
            String extension = null;
            try {
                extension = MimeTypeMap.getSingleton().getExtensionFromMimeType(getContentResolver().getType(uri));
            } catch (RuntimeException e) {
                // Then the name stays as it is.
            }
            if (extension != null) name += "." + extension;
        }
        return name;
    }

    /** A file name with nothing a folder or another system would trip over. */
    private static String safeName(String name) {
        if (name == null) name = "";
        name = name.substring(name.lastIndexOf('/') + 1).replaceAll("[\\\\:*?\"<>|\\p{Cntrl}]", "_").trim();
        while (name.startsWith(".")) name = name.substring(1);
        if (name.length() > 120) name = name.substring(name.length() - 120);
        return name.isEmpty() ? "untitled" : name;
    }

    private static String withExtension(String name, String extension) {
        return name.indexOf('.') < 0 && !extension.isEmpty() ? name + "." + extension : name;
    }

    private static File unique(File folder, String name) {
        File file = new File(folder, name);
        int dot = name.lastIndexOf('.');
        String stem = dot > 0 ? name.substring(0, dot) : name;
        String extension = dot > 0 ? name.substring(dot) : "";
        for (int i = 2; file.exists(); i++) file = new File(folder, stem + " (" + i + ")" + extension);
        return file;
    }

    // ---- messages --------------------------------------------------------------------------------------------------

    private void toast(String text) {
        handler.post(() -> Toast.makeText(this, text, Toast.LENGTH_LONG).show());
    }

    /** Shows why the last run ended, when it crashed: the Rust panic, else what Android recorded. */
    private void reportLastCrash() {
        if (isFinishing()) return;
        File file = new File(getFilesDir(), "crash.txt");
        String text = file.isFile() ? readText(file) : null;
        file.delete();
        long seen = links.getLong("exitSeen", 0);
        List<ApplicationExitInfo> exits = getSystemService(ActivityManager.class).getHistoricalProcessExitReasons(null, 0, 1);
        if (!exits.isEmpty()) {
            ApplicationExitInfo last = exits.get(0);
            int reason = last.getReason();
            boolean crash = reason == ApplicationExitInfo.REASON_CRASH || reason == ApplicationExitInfo.REASON_CRASH_NATIVE
                    || reason == ApplicationExitInfo.REASON_ANR || reason == ApplicationExitInfo.REASON_LOW_MEMORY;
            if (last.getTimestamp() > seen) {
                links.edit().putLong("exitSeen", last.getTimestamp()).apply();
                if (crash) text = (text == null ? "" : text + "\n") + "Android: " + reason + " " + last.getDescription();
            }
        }
        if (text == null || text.trim().isEmpty()) return;
        String report = text;
        new AlertDialog.Builder(this)
                .setTitle("Lần chạy trước của PhotoCraft bị dừng đột ngột")
                .setMessage(report)
                .setPositiveButton("Đóng", null)
                .setNeutralButton("Chép lỗi", (dialog, which) ->
                        getSystemService(ClipboardManager.class).setPrimaryClip(ClipData.newPlainText("PhotoCraft", report)))
                .show();
    }
}
