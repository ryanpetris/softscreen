package dev.petris.softscreen;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotSame;
import static org.junit.Assert.assertSame;
import static org.robolectric.Shadows.shadowOf;

import android.content.Context;
import android.content.ContextWrapper;
import android.net.nsd.NsdManager;
import android.net.nsd.NsdServiceInfo;
import android.os.Looper;
import java.time.Duration;
import java.util.concurrent.Executor;
import org.junit.Before;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.RuntimeEnvironment;
import org.robolectric.annotation.Config;
import org.robolectric.annotation.Implementation;
import org.robolectric.annotation.Implements;
import org.robolectric.shadow.api.Shadow;

@RunWith(RobolectricTestRunner.class)
@Config(sdk = 34, manifest = Config.NONE, shadows = {NearbyDiscoveryTest.Nsd.class,
    NearbyDiscoveryTest.NativeCallbacks.class}, instrumentedPackages = "dev.petris.softscreen")
public class NearbyDiscoveryTest {
    private static final String TYPE = "_softscreen._tcp";
    private NearbyDiscovery nearby;
    private Nsd nsd;

    @Implements(NsdManager.class)
    public static class Nsd {
        int starts, watches;
        NsdManager.DiscoveryListener listener;
        NsdManager.ServiceInfoCallback watch;

        @Implementation
        protected void discoverServices(String type, int protocol, NsdManager.DiscoveryListener listener) {
            starts++;
            this.listener = listener;
        }

        @Implementation protected void stopServiceDiscovery(NsdManager.DiscoveryListener listener) {}

        @Implementation
        protected void registerServiceInfoCallback(NsdServiceInfo info, Executor executor,
                NsdManager.ServiceInfoCallback watch) {
            watches++;
            this.watch = watch;
        }
    }

    @Implements(value = NearbyDiscovery.class, isInAndroidSdk = false)
    public static class NativeCallbacks {
        @Implementation protected static void lost(long browser, long service) {}
    }

    @Before public void openChooser() {
        NsdManager manager = Shadow.newInstanceOf(NsdManager.class);
        nsd = Shadow.extract(manager);
        nearby = new NearbyDiscovery(new ContextWrapper(RuntimeEnvironment.getApplication()) {
            @Override public Object getSystemService(String name) {
                return NSD_SERVICE.equals(name) ? manager : super.getSystemService(name);
            }
        });
        nearby.setForeground(true);
        browse(1);
        assertEquals(1, nsd.starts);
    }

    private void browse(long id) {
        nearby.browse(id, TYPE, "pin", 8, 8);
    }

    private void advance(long millis) {
        shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(millis));
    }

    @Test public void failedStartsBackOffUntilDiscoverySucceeds() {
        for (long delay : new long[] {250, 500, 1000, 2000, 4000, 4000}) {
            NsdManager.DiscoveryListener old = nsd.listener;
            old.onStartDiscoveryFailed(TYPE, NsdManager.FAILURE_INTERNAL_ERROR);
            advance(delay - 1);
            assertSame(old, nsd.listener);
            advance(1);
            assertNotSame(old, nsd.listener);
        }
        nsd.listener.onDiscoveryStarted(TYPE);
        nsd.listener.onDiscoveryStopped(TYPE);
        advance(250);
        assertEquals(8, nsd.starts);
    }

    @Test public void replacementBackgroundStopAndCloseCancelRetries() {
        NsdManager.DiscoveryListener old = nsd.listener;
        old.onStartDiscoveryFailed(TYPE, NsdManager.FAILURE_INTERNAL_ERROR);
        advance(0);
        browse(2);
        old.onDiscoveryStopped(TYPE);
        advance(4000);
        assertEquals(2, nsd.starts);
        nsd.listener.onDiscoveryStopped(TYPE);
        advance(0);
        nearby.setForeground(false);
        advance(4000);
        assertEquals(2, nsd.starts);
        nearby.setForeground(true);
        nsd.listener.onDiscoveryStopped(TYPE);
        advance(0);
        browse(0);
        advance(4000);
        assertEquals(3, nsd.starts);
        browse(3);
        nsd.listener.onDiscoveryStopped(TYPE);
        advance(0);
        nearby.close();
        advance(4000);
        assertEquals(4, nsd.starts);
    }

    @Test public void failedWatchRetriesOnlyWhileTheServiceIsPresent() {
        NsdServiceInfo found = new NsdServiceInfo();
        found.setServiceName("Receiver");
        nsd.listener.onServiceFound(found);
        advance(0);
        assertEquals(1, nsd.watches);
        nsd.watch.onServiceInfoCallbackRegistrationFailed(NsdManager.FAILURE_MAX_LIMIT);
        advance(4000);
        assertEquals(2, nsd.watches);
        nsd.watch.onServiceInfoCallbackRegistrationFailed(NsdManager.FAILURE_INTERNAL_ERROR);
        nsd.listener.onServiceLost(found);
        advance(4000);
        assertEquals(2, nsd.watches);
        nsd.listener.onServiceFound(found);
        advance(0);
        nsd.watch.onServiceInfoCallbackRegistrationFailed(NsdManager.FAILURE_BAD_PARAMETERS);
        advance(4000);
        assertEquals(3, nsd.watches);
    }
}
