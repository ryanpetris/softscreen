package dev.petris.softscreen;

import android.Manifest;
import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.projection.MediaProjectionManager;
import android.net.Uri;
import android.os.Bundle;
import android.os.Build;
import android.provider.Settings;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewTreeObserver;
import android.view.WindowManager;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.widget.FrameLayout;
import android.widget.Toast;
import java.io.File;
import java.util.ArrayList;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStream;

public final class SoftscreenActivity extends NativeActivity {
    static {
        System.loadLibrary("gstreamer_android");
        System.loadLibrary("softscreen");
    }
    private static native void lifecycle(int state);
    private static final int SAVE_ISSUER = 1;
    private static final int KEYBOARD_HIDDEN = 0;
    private static final int KEYBOARD_RECEIVE_PIN = 2;
    private static final int KEYBOARD_CAST_PIN = 3;
    private View nativeContent;
    private PinKeyboard pinKeyboard;
    private int pendingKeyboard = KEYBOARD_HIDDEN;
    private byte[] pendingIssuer;
    private long senderRequest;
    private boolean senderAudio;
    private String senderAdmission;
    private boolean destroyed;
    /** Set by native code after presenting the first frame. */
    public volatile boolean presented;
    private final ProjectionClient projection = new ProjectionClient(this);
    private final NearbyDiscovery nearby = new NearbyDiscovery(this);

    static native boolean requestActive(long id);
    static native int duplicateAdmissionSocket(long id);
    static native void admissionSubmitted(long id);
    static native void projectionCancelled(long id);
    static native void castUpdate(long id, String message, boolean finished, boolean failed, int kind);
    static native long closeRequest();

    static void castStatus(long id, String message, boolean finished, boolean failed) {
        castUpdate(id, message, finished, failed, 0);
    }

    public void observeCast() {
        runOnUiThread(() -> {
            if (!destroyed) projection.observe();
        });
    }

    public void backgroundCast() {
        runOnUiThread(() -> moveTaskToBack(true));
    }

    public String pasteText() {
        ClipData clip = getSystemService(ClipboardManager.class).getPrimaryClip();
        CharSequence text = clip == null || clip.getItemCount() == 0 ? null : clip.getItemAt(0).getText();
        return text == null ? "" : text.toString();
    }

    public String deviceName() {
        String name = Settings.Global.getString(getContentResolver(), Settings.Global.DEVICE_NAME);
        return name == null || name.trim().isEmpty() ? Build.MODEL : name;
    }

    public void setKeyboard(int mode) {
        runOnUiThread(() -> applyKeyboard(mode));
    }

    private void applyKeyboard(int mode) {
        if (destroyed) return;
        if (mode != KEYBOARD_HIDDEN && !hasWindowFocus()) {
            pendingKeyboard = mode;
            return;
        }
        pendingKeyboard = KEYBOARD_HIDDEN;
        InputMethodManager keyboard = getSystemService(InputMethodManager.class);
        if (mode == KEYBOARD_RECEIVE_PIN || mode == KEYBOARD_CAST_PIN) {
            pinKeyboard.acceptGroupedPin = mode == KEYBOARD_CAST_PIN;
            pinKeyboard.setVisibility(View.VISIBLE);
            pinKeyboard.requestFocus();
            keyboard.showSoftInput(pinKeyboard, InputMethodManager.SHOW_IMPLICIT);
            return;
        }
        nativeContent.requestFocus();
        pinKeyboard.setVisibility(View.GONE);
        if (mode == KEYBOARD_HIDDEN) {
            keyboard.hideSoftInputFromWindow(nativeContent.getWindowToken(), 0);
        } else {
            keyboard.showSoftInput(nativeContent, InputMethodManager.SHOW_IMPLICIT);
        }
    }

    // The Rust editor renders and edits the PIN. The Android view supplies
    // the keyboard type and forwards key events to the native input queue.
    private final class PinKeyboard extends View {
        private boolean acceptGroupedPin;

        PinKeyboard() {
            super(SoftscreenActivity.this);
            setFocusableInTouchMode(true);
            setImportantForAccessibility(IMPORTANT_FOR_ACCESSIBILITY_NO);
            setVisibility(GONE);
        }

        @Override public boolean onCheckIsTextEditor() {
            return true;
        }

        @Override public InputConnection onCreateInputConnection(EditorInfo info) {
            info.inputType = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_VARIATION_PASSWORD;
            info.imeOptions = EditorInfo.IME_ACTION_DONE | EditorInfo.IME_FLAG_NO_EXTRACT_UI
                | EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING;
            return new BaseInputConnection(this, false) {
                @Override public boolean deleteSurroundingText(int before, int after) {
                    for (int i = 0; i < Math.min(before, 6); i++) sendKey(KeyEvent.KEYCODE_DEL);
                    for (int i = 0; i < Math.min(after, 6); i++) sendKey(KeyEvent.KEYCODE_FORWARD_DEL);
                    return true;
                }

                @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
                    return deleteSurroundingText(before, after);
                }

                @Override public boolean sendKeyEvent(KeyEvent event) {
                    if (!PinKeyboard.this.hasFocus()) return false;
                    // The native input queue requires individual key events.
                    String text = event.getCharacters();
                    if (text != null) {
                        // Cast accepts the spacing used by the receiver's displayed PIN.
                        if (acceptGroupedPin) text = text.replace(" ", "");
                        if (!text.chars().allMatch(ch -> ch >= '0' && ch <= '9')) return false;
                        for (int i = 0; i < Math.min(text.length(), 6); i++) {
                            sendKey(KeyEvent.KEYCODE_0 + text.charAt(i) - '0');
                        }
                    } else {
                        super.sendKeyEvent(event);
                    }
                    return true;
                }

                private void sendKey(int code) {
                    sendKeyEvent(new KeyEvent(KeyEvent.ACTION_DOWN, code));
                    sendKeyEvent(new KeyEvent(KeyEvent.ACTION_UP, code));
                }
            };
        }
    }

    public int nearbyPublisherTransport(String interfaceName, byte[] address) {
        return nearby.publisherTransport(interfaceName, address);
    }

    public boolean setNearbyPublisherWifiMulticast(boolean active) {
        return nearby.setPublisherWifiMulticast(active);
    }

    public void browseNearby(long id, String type, String pinKey, int maxPeers, int maxAddresses) {
        runOnUiThread(() -> nearby.browse(id, type, pinKey, maxPeers, maxAddresses));
    }

    // Activity request codes use 16 bits. Distinct codes keep a late picker result
    // from completing a newer request after the original sender has closed.
    private static int requestCode(long id, int stage) {
        return (int) (id % 16000) * 4 + 4 + stage;
    }

    public void decideCast(long id, int kind, String text) {
        runOnUiThread(() -> {
            if (!destroyed) projection.decide(id, kind, text);
        });
    }

    public void requestProjection(long id, String admission, boolean audio) {
        runOnUiThread(() -> {
            if (!requestActive(id)) return;
            if (senderRequest != 0) dismissProjection(senderRequest);
            senderRequest = id;
            senderAudio = audio;
            senderAdmission = admission;
            ArrayList<String> permissions = new ArrayList<>();
            if (audio && checkSelfPermission(Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED)
                permissions.add(Manifest.permission.RECORD_AUDIO);
            if (Build.VERSION.SDK_INT >= 33 &&
                    checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED)
                permissions.add(Manifest.permission.POST_NOTIFICATIONS);
            try {
                if (permissions.isEmpty()) projection.bindLaunch(id);
                else requestPermissions(permissions.toArray(new String[0]), requestCode(id, 1));
            } catch (RuntimeException e) {
                projectionFailed(id, e.toString());
            }
        });
    }

    @Override public void onRequestPermissionsResult(int request, String[] names, int[] grants) {
        super.onRequestPermissionsResult(request, names, grants);
        long id = senderRequest;
        if (id != 0 && request == requestCode(id, 1) && requestActive(id)) projection.bindLaunch(id);
    }

    void chooseProjection(long id) {
        if (senderRequest != id || !requestActive(id)) {
            projection.cancelLaunch(id);
            return;
        }
        try {
            MediaProjectionManager manager = getSystemService(MediaProjectionManager.class);
            // SystemUI offers single-app sharing on builds that support it.
            startActivityForResult(manager.createScreenCaptureIntent(), requestCode(id, 2));
        } catch (RuntimeException e) {
            projectionFailed(id, e.toString());
        }
    }

    private void clearProjection(long id) {
        senderRequest = 0;
        senderAdmission = null;
        projection.cancelLaunch(id);
    }

    private void dismissProjection(long id) {
        clearProjection(id);
        finishActivity(requestCode(id, 2));
    }

    void projectionFailed(long id, String message) {
        if (senderRequest != id) return;
        dismissProjection(id);
        castStatus(id, message, true, true);
    }

    // Ends a request, stopping its cast if the user asked to. A cast the
    // service took reports its end once the service releases the projection.
    // Anything before submission ends in this activity.
    public void closeSender(long id, boolean stop) {
        // The service can take an explicit stop even if teardown prevents
        // this activity from running the posted work.
        if (stop && id != 0) projection.recordStop(id);
        runOnUiThread(() -> {
            if (senderRequest == id) {
                dismissProjection(id);
                projectionCancelled(id);
            } else if (!destroyed && !(stop && projection.stop(id))) {
                projectionCancelled(id);
            }
        });
    }

    @Override public void onResume() {
        super.onResume();
        nearby.setForeground(true);
        projection.setResumed(true);
        lifecycle(1);
    }

    @Override public void onPause() {
        nearby.setForeground(false);
        projection.setResumed(false);
        lifecycle(0);
        super.onPause();
    }

    @Override public void onDestroy() {
        destroyed = true;
        nearby.close();
        // The native thread joins sender work before super.onDestroy returns,
        // and this thread can no longer deliver its results. Closing the
        // request also returns a cast whose Stop the user pressed before the
        // sender work passed it on.
        long pressed = closeRequest();
        projection.close(isFinishing(), pressed);
        lifecycle(-1);
        super.onDestroy();
        // Winit allows one event loop per process. The provider lives in the main process.
        android.os.Process.killProcess(android.os.Process.myPid());
    }

    @Override public void onCreate(Bundle state) {
        try {
            org.freedesktop.gstreamer.GStreamer.init(getApplicationContext());
        } catch (Exception e) {
            throw new IllegalStateException("Could not initialize GStreamer", e);
        }
        super.onCreate(state);
        // Keep the starting window visible until the native surface has a frame.
        FrameLayout content = findViewById(android.R.id.content);
        nativeContent = content.getChildAt(0);
        nativeContent.setFocusableInTouchMode(true);
        pinKeyboard = new PinKeyboard();
        content.addView(pinKeyboard, new FrameLayout.LayoutParams(1, 1));
        content.getViewTreeObserver().addOnPreDrawListener(new ViewTreeObserver.OnPreDrawListener() {
            @Override public boolean onPreDraw() {
                if (!presented) return false;
                content.getViewTreeObserver().removeOnPreDrawListener(this);
                return true;
            }
        });
        if (state != null) pendingIssuer = state.getByteArray("pendingIssuer");
        hideBars();
    }

    @Override public void onSaveInstanceState(Bundle state) {
        super.onSaveInstanceState(state);
        if (pendingIssuer != null) state.putByteArray("pendingIssuer", pendingIssuer);
    }

    public void exportIssuer(byte[] pem) {
        runOnUiThread(() -> {
            if (pendingIssuer != null) return;
            Intent save = new Intent(Intent.ACTION_CREATE_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("application/x-pem-file")
                .putExtra(Intent.EXTRA_TITLE, "Softscreen-issuer.pem");
            pendingIssuer = pem;
            try {
                startActivityForResult(save, SAVE_ISSUER);
            } catch (RuntimeException e) {
                pendingIssuer = null;
                exportError(e);
            }
        });
    }

    @Override protected void onActivityResult(int request, int result, Intent data) {
        super.onActivityResult(request, result, data);
        long id = senderRequest;
        if (id != 0 && request == requestCode(id, 2)) {
            try {
                if (!requestActive(id)) return;
                if (result == RESULT_CANCELED) {
                    projectionCancelled(id);
                } else if (result != RESULT_OK || data == null) {
                    castStatus(id, "Missing screen sharing permission", true, true);
                } else {
                    boolean audio = senderAudio && checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                        == PackageManager.PERMISSION_GRANTED;
                    projection.start(id, data, senderAdmission, audio);
                }
            } finally {
                clearProjection(id);
            }
            return;
        }
        if (request != SAVE_ISSUER) return;
        byte[] pem = pendingIssuer;
        pendingIssuer = null;
        if (result != RESULT_OK) return;
        Uri uri = data == null ? null : data.getData();
        if (pem == null || uri == null || !"content".equals(uri.getScheme())) {
            exportError(new IOException("Missing certificate or destination"));
            return;
        }
        new Thread(() -> {
            try (OutputStream out = getContentResolver().openOutputStream(uri, "wt")) {
                if (out == null) throw new IOException("Cannot open destination");
                out.write(pem);
            } catch (IOException | RuntimeException e) {
                exportError(e);
            }
        }, "issuer-export").start();
    }

    private void exportError(Exception e) {
        runOnUiThread(() -> Toast.makeText(this, "Cannot save certificate: " + e.getMessage(),
            Toast.LENGTH_LONG).show());
    }

    @SuppressWarnings("deprecation")
    private void hideBars() {
        if (Build.VERSION.SDK_INT >= 30) {
            WindowInsetsController bars = getWindow().getInsetsController();
            if (bars != null) {
                bars.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
                bars.hide(WindowInsets.Type.systemBars());
            }
            return;
        }
        getWindow().getDecorView().setSystemUiVisibility(View.SYSTEM_UI_FLAG_IMMERSIVE_STICKY
            | View.SYSTEM_UI_FLAG_FULLSCREEN | View.SYSTEM_UI_FLAG_HIDE_NAVIGATION
            | View.SYSTEM_UI_FLAG_LAYOUT_STABLE | View.SYSTEM_UI_FLAG_LAYOUT_FULLSCREEN
            | View.SYSTEM_UI_FLAG_LAYOUT_HIDE_NAVIGATION);
    }

    @Override public void onWindowFocusChanged(boolean focus) {
        super.onWindowFocusChanged(focus);
        if (focus) {
            hideBars();
            if (pendingKeyboard != KEYBOARD_HIDDEN) {
                // Let Android finish restoring the input target first.
                nativeContent.post(() -> {
                    if (pendingKeyboard != KEYBOARD_HIDDEN) applyKeyboard(pendingKeyboard);
                });
            }
        }
    }

    public void keepScreenOn(boolean on) {
        int flag = WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON;
        runOnUiThread(() -> {
            if (on) getWindow().addFlags(flag);
            else getWindow().clearFlags(flag);
        });
    }

    public void copyText(String text) {
        getSystemService(ClipboardManager.class).setPrimaryClip(ClipData.newPlainText("Softscreen", text));
    }

    public void copyFrame(byte[] png) throws IOException {
        File file = File.createTempFile("frame-", ".png", getCacheDir());
        try (FileOutputStream out = new FileOutputStream(file)) {
            out.write(png);
        }
        Uri uri = new Uri.Builder().scheme("content").authority("dev.petris.softscreen.frames")
            .appendPath(file.getName()).build();
        getSystemService(ClipboardManager.class).setPrimaryClip(
            ClipData.newUri(getContentResolver(), "Softscreen", uri));
        File[] older = getCacheDir().listFiles((dir, name) -> FrameProvider.isFrame(name));
        if (older != null) {
            for (File other : older) if (!file.equals(other)) other.delete();
        }
    }
}
