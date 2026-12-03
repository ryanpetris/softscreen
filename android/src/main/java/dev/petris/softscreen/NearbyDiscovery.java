package dev.petris.softscreen;

import android.annotation.SuppressLint;
import android.annotation.TargetApi;
import android.content.Context;
import android.net.ConnectivityManager;
import android.net.LinkAddress;
import android.net.LinkProperties;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.nsd.NsdManager;
import android.net.nsd.NsdServiceInfo;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.ext.SdkExtensions;
import android.util.Log;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.Objects;

final class NearbyDiscovery {
    private static final String TAG = "SoftscreenNSD";
    private static final int DNS_SD = NsdManager.PROTOCOL_DNS_SD;
    private static final long BROWSE_RETRY_MIN_MS = 250;
    private static final long BROWSE_RETRY_MAX_MS = 4_000;
    private static final long LEGACY_REFRESH_MS = 30_000;
    private static final int PUBLISH_WIFI = 1;
    private static final int PUBLISH_ETHERNET = 2;

    // NSD requests, callbacks, and Activity lifecycle transitions share the main looper.
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Context context;
    private boolean foreground;
    private boolean closed;
    private NsdManager nsd;
    private WifiManager.MulticastLock multicast;
    private WifiManager.MulticastLock publisherMulticast;
    private BrowseRequest wantedBrowse;
    private Browser browser;
    private Runnable browseRetry;
    private long browseRetryDelay = BROWSE_RETRY_MIN_MS;
    private Resolver resolving;
    private long nextService;

    NearbyDiscovery(Context context) {
        this.context = context;
    }

    private static native void resolved(long browser, long service, String name,
        String[] addresses, int port, boolean requirePin);
    private static native void lost(long browser, long service);

    void setForeground(boolean foreground) {
        synchronized (this) {
            this.foreground = foreground;
            if (!foreground) setPublisherWifiMulticast(false);
        }
        syncBrowsing();
    }

    void close() {
        closed = true;
        setForeground(false);
        wantedBrowse = null;
    }

    @SuppressWarnings("deprecation") // The publisher periodically takes a snapshot of the current links.
    synchronized int publisherTransport(String interfaceName, byte[] address) {
        if (!foreground) return 0;
        ConnectivityManager manager = context.getSystemService(ConnectivityManager.class);
        if (manager == null) return 0;
        for (Network network : manager.getAllNetworks()) {
            NetworkCapabilities capabilities = manager.getNetworkCapabilities(network);
            if (capabilities == null || !capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)) {
                continue;
            }
            boolean wifi = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI);
            boolean ethernet = capabilities.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET);
            if (!wifi && !ethernet) continue;
            LinkProperties link = manager.getLinkProperties(network);
            if (link == null || !interfaceName.equals(link.getInterfaceName())) continue;
            for (LinkAddress linkAddress : link.getLinkAddresses()) {
                if (Arrays.equals(address, linkAddress.getAddress().getAddress())) {
                    return wifi ? PUBLISH_WIFI : PUBLISH_ETHERNET;
                }
            }
        }
        return 0;
    }

    synchronized boolean setPublisherWifiMulticast(boolean active) {
        if (active) {
            if (!foreground) return false;
            if (publisherMulticast == null) publisherMulticast = acquireMulticast();
            return publisherMulticast != null;
        }
        releaseMulticast(publisherMulticast);
        publisherMulticast = null;
        return true;
    }

    void browse(long id, String type, String pinKey, int maxPeers, int maxAddresses) {
        if (closed) return;
        stopBrowsing();
        wantedBrowse = id == 0 ? null : new BrowseRequest(id, type, pinKey, maxPeers, maxAddresses);
        syncBrowsing();
    }

    private void syncBrowsing() {
        if (closed || !foreground) {
            stopBrowsing();
            return;
        }
        if (wantedBrowse == null || browser != null || browseRetry != null) return;

        try {
            if (nsd == null) nsd = context.getSystemService(NsdManager.class);
            if (nsd == null) {
                scheduleBrowseRetry();
                return;
            }
            browser = new Browser(wantedBrowse);
            syncMulticast();
            nsd.discoverServices(wantedBrowse.type, DNS_SD, browser);
        } catch (RuntimeException e) {
            Log.w(TAG, "Cannot start browsing", e);
            if (browser != null) browseStopped(browser);
            scheduleBrowseRetry();
        }
    }

    private void scheduleBrowseRetry() {
        browseRetry = () -> {
            browseRetry = null;
            syncBrowsing();
        };
        main.postDelayed(browseRetry, browseRetryDelay);
        browseRetryDelay = Math.min(2 * browseRetryDelay, BROWSE_RETRY_MAX_MS);
    }

    private void syncMulticast() {
        if (Build.VERSION.SDK_INT >= 34 || (Build.VERSION.SDK_INT >= 33
                && SdkExtensions.getExtensionVersion(Build.VERSION_CODES.TIRAMISU) >= 7)) return;

        if (foreground && browser != null) {
            if (multicast == null) multicast = acquireMulticast();
        } else {
            releaseMulticast(multicast);
            multicast = null;
        }
    }

    private WifiManager.MulticastLock acquireMulticast() {
        WifiManager wifi = context.getApplicationContext().getSystemService(WifiManager.class);
        if (wifi == null) return null;
        try {
            WifiManager.MulticastLock lock = wifi.createMulticastLock(TAG);
            lock.acquire();
            return lock;
        } catch (RuntimeException e) {
            Log.w(TAG, "Cannot enable Wi-Fi multicast", e);
            return null;
        }
    }

    private void releaseMulticast(WifiManager.MulticastLock lock) {
        if (lock == null) return;
        try {
            lock.release();
        } catch (RuntimeException e) {
            Log.w(TAG, "Cannot release Wi-Fi multicast", e);
        }
    }

    private static boolean usable(InetAddress address) {
        return !address.isAnyLocalAddress() && !address.isLoopbackAddress()
            && !address.isMulticastAddress() && !address.getHostAddress().equals("255.255.255.255")
            && !(address instanceof Inet6Address && address.isLinkLocalAddress());
    }

    private void stopBrowsing() {
        if (browseRetry != null) {
            main.removeCallbacks(browseRetry);
            browseRetry = null;
        }
        browseRetryDelay = BROWSE_RETRY_MIN_MS;
        Browser old = browser;
        if (old == null) return;
        browseStopped(old);
        try {
            nsd.stopServiceDiscovery(old);
        } catch (RuntimeException e) {
            Log.w(TAG, "Cannot stop browsing", e);
        }
    }

    private void browseStopped(Browser old) {
        if (browser != old) return;
        browser = null;
        lost(old.id, 0);
        main.removeCallbacks(old.refresh);
        if (Build.VERSION.SDK_INT >= 34) {
            for (Service service : old.services.values()) service.watch.stop();
        }
        old.services.clear();
        syncMulticast();
    }

    private static final class ServiceKey {
        final String name;
        final Network network;

        ServiceKey(NsdServiceInfo info) {
            name = info.getServiceName();
            network = Build.VERSION.SDK_INT >= 33 ? info.getNetwork() : null;
        }

        @Override public boolean equals(Object other) {
            if (!(other instanceof ServiceKey)) return false;
            ServiceKey key = (ServiceKey) other;
            return name.equals(key.name) && Objects.equals(network, key.network);
        }

        @Override public int hashCode() {
            return Objects.hash(name, network);
        }
    }

    private static final class BrowseRequest {
        final long id;
        final String type;
        final String pinKey;
        final int maxPeers;
        final int maxAddresses;

        BrowseRequest(long id, String type, String pinKey, int maxPeers, int maxAddresses) {
            this.id = id;
            this.type = type;
            this.pinKey = pinKey;
            this.maxPeers = maxPeers;
            this.maxAddresses = maxAddresses;
        }
    }

    private final class Browser implements NsdManager.DiscoveryListener {
        final long id;
        final String pinKey;
        final int maxPeers;
        final int maxAddresses;
        final Map<ServiceKey, Service> services = new LinkedHashMap<>();
        final Runnable refresh = this::refreshLegacy;

        Browser(BrowseRequest request) {
            id = request.id;
            pinKey = request.pinKey;
            maxPeers = request.maxPeers;
            maxAddresses = request.maxAddresses;
        }

        private void refreshLegacy() {
            if (browser != this) return;
            for (Service service : services.values()) {
                if (resolving == null || resolving.service != service) service.queried = false;
            }
            resolveNext();
            main.postDelayed(refresh, LEGACY_REFRESH_MS);
        }

        @Override public void onDiscoveryStarted(String type) {
            main.post(() -> {
                if (browser != this) return;
                browseRetryDelay = BROWSE_RETRY_MIN_MS;
                if (Build.VERSION.SDK_INT < 34) main.postDelayed(refresh, LEGACY_REFRESH_MS);
            });
        }

        @Override public void onStartDiscoveryFailed(String type, int error) {
            discoveryEnded("Browse failed: " + error);
        }

        @Override public void onStopDiscoveryFailed(String type, int error) {
            discoveryEnded("Browse stop failed: " + error);
        }

        @Override public void onDiscoveryStopped(String type) {
            discoveryEnded(null);
        }

        private void discoveryEnded(String failure) {
            main.post(() -> {
                if (browser != this) return;
                if (failure != null) Log.w(TAG, failure);
                browseStopped(this);
                scheduleBrowseRetry();
            });
        }

        @Override public void onServiceFound(NsdServiceInfo info) {
            main.post(() -> {
                if (browser != this || services.size() >= maxPeers
                        || info.getServiceName() == null) return;
                ServiceKey key = new ServiceKey(info);
                if (services.containsKey(key)) return;
                Service service = new Service(this, key, info);
                services.put(key, service);
                if (Build.VERSION.SDK_INT >= 34) {
                    service.watch = new ServiceWatch(service);
                    service.watch.start();
                } else {
                    resolveNext();
                }
            });
        }

        @Override public void onServiceLost(NsdServiceInfo info) {
            main.post(() -> {
                if (browser != this || info.getServiceName() == null) return;
                Service service = services.remove(new ServiceKey(info));
                if (service == null) return;
                lost(id, service.id);
                if (Build.VERSION.SDK_INT >= 34) service.watch.stop();
            });
        }
    }

    private final class Service {
        final Browser owner;
        final ServiceKey key;
        final NsdServiceInfo found;
        final long id = ++nextService;
        ServiceWatch watch;
        boolean queried;

        Service(Browser owner, ServiceKey key, NsdServiceInfo found) {
            this.owner = owner;
            this.key = key;
            this.found = found;
        }

        boolean current() {
            return browser == owner && owner.services.get(key) == this;
        }

        @SuppressWarnings("deprecation")
        void publish(NsdServiceInfo info) {
            if (!current()) return;
            ArrayList<String> addresses = new ArrayList<>();
            for (InetAddress ip : Build.VERSION.SDK_INT >= 34 ? info.getHostAddresses()
                    : Collections.singletonList(info.getHost())) {
                if (ip == null || !usable(ip)) continue;
                String address = ip.getHostAddress();
                if (addresses.contains(address)) continue;
                addresses.add(address);
                if (addresses.size() == owner.maxAddresses) break;
            }
            byte[] pin = info.getAttributes().get(owner.pinKey);
            resolved(owner.id, id, key.name, addresses.toArray(new String[0]), info.getPort(),
                pin != null && pin.length == 1 && pin[0] == '1');
        }
    }

    @SuppressLint("UseRequiresApi")
    @TargetApi(34)
    private final class ServiceWatch implements NsdManager.ServiceInfoCallback {
        final Service service;
        final Runnable retry = this::start;
        boolean registered;

        ServiceWatch(Service service) {
            this.service = service;
        }

        void start() {
            try {
                nsd.registerServiceInfoCallback(service.found, main::post, this);
                registered = true;
            } catch (IllegalArgumentException | SecurityException e) {
                Log.w(TAG, "Cannot watch receiver", e);
                end(false);
            } catch (RuntimeException e) {
                Log.w(TAG, "Cannot watch receiver", e);
                end(true);
            }
        }

        void stop() {
            main.removeCallbacks(retry);
            if (!registered) return;
            try {
                nsd.unregisterServiceInfoCallback(this);
            } catch (RuntimeException e) {
                Log.w(TAG, "Cannot stop watching receiver", e);
            }
        }

        @Override public void onServiceUpdated(NsdServiceInfo info) {
            service.publish(info);
        }

        @Override public void onServiceLost() {
            if (service.current()) lost(service.owner.id, service.id);
        }

        @Override public void onServiceInfoCallbackRegistrationFailed(int error) {
            Log.w(TAG, "Receiver watch failed: " + error);
            end(error == NsdManager.FAILURE_ALREADY_ACTIVE || error == NsdManager.FAILURE_INTERNAL_ERROR
                || error == NsdManager.FAILURE_MAX_LIMIT);
        }

        @Override public void onServiceInfoCallbackUnregistered() {
            end(true);
        }

        private void end(boolean retryable) {
            if (!service.current()) return;
            registered = false;
            lost(service.owner.id, service.id);
            main.removeCallbacks(retry);
            // NSD may not announce this receiver again until it leaves the network.
            if (retryable) main.postDelayed(retry, BROWSE_RETRY_MAX_MS);
            else service.owner.services.remove(service.key);
        }
    }

    // Older NSD releases allow one one-shot resolve at a time and cannot cancel it.
    @SuppressWarnings("deprecation")
    private void resolveNext() {
        while (browser != null && resolving == null) {
            Service pending = browser.services.values().stream().filter(service -> !service.queried)
                .findFirst().orElse(null);
            if (pending == null) return;
            pending.queried = true;
            resolving = new Resolver(pending);
            try {
                nsd.resolveService(pending.found, resolving);
            } catch (RuntimeException e) {
                Log.w(TAG, "Cannot resolve receiver", e);
                resolving = null;
            }
        }
    }

    private final class Resolver implements NsdManager.ResolveListener {
        final Service service;

        Resolver(Service service) {
            this.service = service;
        }

        @Override public void onServiceResolved(NsdServiceInfo info) {
            main.post(() -> finish(info));
        }

        @Override public void onResolveFailed(NsdServiceInfo info, int error) {
            main.post(() -> finish(null));
        }

        void finish(NsdServiceInfo info) {
            if (resolving != this) return;
            resolving = null;
            if (info != null) service.publish(info);
            else if (service.current()) lost(service.owner.id, service.id);
            resolveNext();
        }
    }
}
