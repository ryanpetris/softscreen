package dev.petris.softscreen;

import static org.junit.Assert.assertArrayEquals;
import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.robolectric.Shadows.shadowOf;

import android.Manifest;
import android.app.Activity;
import android.content.ComponentName;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Binder;
import android.os.Handler;
import android.os.Looper;
import android.os.Messenger;
import org.junit.Before;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.annotation.Config;
import org.robolectric.annotation.Implementation;
import org.robolectric.annotation.Implements;
import org.robolectric.shadow.api.Shadow;
import org.robolectric.shadows.ShadowActivity;
import org.robolectric.shadows.ShadowService;

@RunWith(RobolectricTestRunner.class)
@Config(sdk = 34, manifest = Config.NONE, shadows = {ProjectionTest.Viewer.class,
    ProjectionTest.Picker.class, ProjectionTest.Capture.class, ProjectionTest.Sender.class},
    instrumentedPackages = "dev.petris.softscreen")
public class ProjectionTest {
    private SoftscreenActivity activity;
    private ShadowActivity viewer;

    @Implements(value = SoftscreenActivity.class, isInAndroidSdk = false)
    public static class Viewer extends ShadowActivity {
        static long cancelled;
        static long socketRequest;
        static long failedRequest;

        @Implementation protected static void __staticInitializer__() {}
        @Implementation protected static boolean requestActive(long id) { return true; }
        @Implementation protected static void projectionCancelled(long id) { cancelled = id; }
        @Implementation protected static int duplicateAdmissionSocket(long id) {
            socketRequest = id;
            return -1;
        }
        @Implementation protected static void castUpdate(long id, String message, boolean finished,
                boolean failed, int kind) {
            if (finished && failed) failedRequest = id;
        }
    }

    @Implements(MediaProjectionManager.class)
    public static class Picker {
        @Implementation protected Intent createScreenCaptureIntent() { return new Intent("capture"); }
        @Implementation protected MediaProjection getMediaProjection(int result, Intent consent) {
            return Shadow.newInstanceOf(MediaProjection.class);
        }
    }

    @Implements(MediaProjection.class)
    public static class Capture {
        static boolean stopped;

        @Implementation protected void registerCallback(MediaProjection.Callback callback, Handler handler) {}
        @Implementation protected void unregisterCallback(MediaProjection.Callback callback) {}
        @Implementation protected void stop() { stopped = true; }
    }

    @Implements(value = ProjectionService.class, isInAndroidSdk = false)
    public static class Sender extends ShadowService {
        static String target;
        static int socket;

        @Implementation protected void loadMedia() {}
        @Implementation protected String startSender(long id, String destination, int fd, boolean audio) {
            target = destination;
            socket = fd;
            return "Sender unavailable";
        }
    }

    @Before public void openViewer() {
        activity = Robolectric.buildActivity(SoftscreenActivity.class).get();
        viewer = shadowOf(activity);
        viewer.grantPermissions(Manifest.permission.POST_NOTIFICATIONS);
    }

    @Test public void tvStartsWithoutAdmissionAndStopsByRequestId() {
        viewer.denyPermissions(Manifest.permission.RECORD_AUDIO);
        activity.requestProjection(11, "target", true, true);
        ShadowActivity.PermissionsRequest permissions = viewer.getLastRequestedPermission();
        assertArrayEquals(new String[] {Manifest.permission.RECORD_AUDIO}, permissions.requestedPermissions);
        activity.onRequestPermissionsResult(permissions.requestCode, permissions.requestedPermissions,
            new int[] {PackageManager.PERMISSION_DENIED});
        int picker = viewer.getNextStartedActivityForResult().requestCode;
        activity.onActivityResult(picker, Activity.RESULT_OK, new Intent("consent"));

        Intent start = viewer.getNextStartedService();
        assertEquals(ProjectionService.class.getName(), start.getComponent().getClassName());
        assertEquals(11, start.getLongExtra("id", 0));
        assertEquals("target", start.getStringExtra("tv"));
        assertFalse(start.hasExtra("admission"));
        assertFalse(start.getBooleanExtra("audio", true));
        assertNotNull(start.getParcelableExtra("observer", Messenger.class));
        assertEquals("consent", start.getParcelableExtra("consent", Intent.class).getAction());
        activity.closeSender(11, true);
        Intent stop = viewer.getNextStartedService();
        assertEquals(ProjectionService.STOP, stop.getAction());
        assertEquals(11, stop.getLongExtra("id", 0));
    }

    @Test public void cancelledTvPickerIgnoresLateConsent() {
        activity.requestProjection(12, "target", true, false);
        int picker = viewer.getNextStartedActivityForResult().requestCode;
        activity.closeSender(12, true);
        assertEquals(12, Viewer.cancelled);
        activity.onActivityResult(picker, Activity.RESULT_OK, new Intent("consent"));
        assertNull(viewer.getNextStartedService());
    }

    @Test public void closedSoftscreenAdmissionFailsBeforeServiceStart() {
        shadowOf(activity.getApplication()).setComponentNameAndServiceForBindService(
            new ComponentName(activity, ProjectionService.class), new Binder());
        activity.requestProjection(15, "ticket", false, false);
        shadowOf(Looper.getMainLooper()).idle();
        // Robolectric counts the launch binding as a started service.
        viewer.clearStartedServices();
        int picker = viewer.getNextStartedActivityForResult().requestCode;
        activity.onActivityResult(picker, Activity.RESULT_OK, new Intent("consent"));
        assertEquals(15, Viewer.socketRequest);
        assertEquals(15, Viewer.failedRequest);
        assertNull(viewer.getNextStartedService());
    }

    @Test public void onlyTvCanStartWithoutASocketAndFailureReleasesCapture() {
        ProjectionService service = Robolectric.buildService(ProjectionService.class).create().get();
        Intent start = new Intent().putExtra("id", 13L).putExtra("consent", new Intent("consent"));
        service.onStartCommand(new Intent(start).putExtra("admission", "ticket"), 0, 1);
        assertNull(Sender.target);
        service.onStartCommand(start.putExtra("tv", "target"), 0, 2);
        assertEquals("target", Sender.target);
        assertEquals(-1, Sender.socket);
        assertTrue(Capture.stopped);
    }

    @Test public void onlyFinishingTheViewerStopsTheTvCast() {
        for (boolean finishing : new boolean[] {false, true}) {
            ProjectionClient client = new ProjectionClient(activity);
            client.start(14, new Intent(activity, ProjectionService.class)
                .putExtra("id", 14L).putExtra("tv", "target"));
            assertNotNull(viewer.getNextStartedService());
            client.close(finishing);
            Intent stop = viewer.getNextStartedService();
            if (finishing) {
                assertEquals(ProjectionService.STOP, stop.getAction());
                assertEquals(14, stop.getLongExtra("id", 0));
            } else {
                assertNull(stop);
            }
        }
    }
}
