package dev.petris.softscreen;

import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.Message;
import android.os.Messenger;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;

// Tracks the service's cast on the viewer's main thread. The service reports
// when a cast ends, and Binder death covers a service process that dies.
final class ProjectionClient implements IBinder.DeathRecipient {
    static final int STOP = 2;
    static final int DECISION = 3;
    static final int MEASURE = 4;
    private final SoftscreenActivity activity;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Messenger observer;
    private final Runnable measure = this::measure;
    private Messenger service;
    private Launch launch;
    private long active;
    private long stopping;
    private boolean probing;
    private boolean observeOnResume;
    private boolean resumed;

    ProjectionClient(SoftscreenActivity activity) {
        this.activity = activity;
        observer = new Messenger(new Handler(Looper.getMainLooper(), this::receive));
    }

    private boolean receive(Message msg) {
        Bundle data = msg.getData();
        long id = data.getLong("id");
        String text = data.getString("message", "");
        if (data.getBoolean("finished")) {
            if (id != active) return true;
            finish(id, text, data.getBoolean("failed"));
            return true;
        }
        if (data.getInt("statusKind") == ProjectionService.STATS) {
            if (id == active) SoftscreenActivity.castUpdate(id, text, false, false, ProjectionService.STATS);
            return true;
        }
        if (id != 0 && (active == 0 || active == id)) {
            Messenger known = service;
            if (!watch(msg.replyTo)) {
                if (active == id) lost(id);
                else reportIdle();
                return true;
            }
            probing = false;
            active = id;
            if (stopping == id) send(STOP, id);
            SoftscreenActivity.castUpdate(id, text, false, false, data.getInt("statusKind"));
            if (service != known) measure();
            return true;
        }
        if (id == 0) reportIdle();
        return true;
    }

    private void reportIdle() {
        if (!probing) return;
        probing = false;
        SoftscreenActivity.castStatus(0, "", true, false);
    }

    private void lost(long id) {
        finish(id, stopping == id ? "" : "Screen sharing service closed", stopping != id);
    }

    private void finish(long id, String text, boolean failed) {
        active = 0;
        unwatch();
        SoftscreenActivity.castStatus(id, text, true, failed);
    }

    // Reports the service's cast, or its absence, once at viewer startup.
    void observe() {
        probing = true;
        observeOnResume = !observeService();
    }

    private boolean observeService() {
        try {
            activity.startService(new Intent(activity, ProjectionService.class)
                .setAction(ProjectionService.OBSERVE).putExtra("observer", observer));
            return true;
        } catch (RuntimeException e) {
            // Android refuses service starts while the viewer is in the
            // background and no service runs.
            android.util.Log.w("Softscreen", "Cannot observe the projection service", e);
            return false;
        }
    }

    void setResumed(boolean resumed) {
        this.resumed = resumed;
        if (resumed && observeOnResume) {
            observeOnResume = false;
            if (probing) observeService();
        }
        measure();
    }

    // Asks for the cast's measurements every second while the viewer is
    // resumed, so at most one answer waits for a frozen viewer.
    private void measure() {
        main.removeCallbacks(measure);
        if (!resumed || service == null) return;
        send(MEASURE, active);
        main.postDelayed(measure, 1000);
    }

    // Follows the service instance that sent a message about the active
    // cast. Returns false if its process has already died.
    private boolean watch(Messenger instance) {
        if (instance == null) return false;
        if (instance.equals(service)) return true;
        unwatch();
        try {
            instance.getBinder().linkToDeath(this, 0);
        } catch (RemoteException e) {
            return false;
        }
        service = instance;
        return true;
    }

    private void unwatch() {
        if (service != null) service.getBinder().unlinkToDeath(this, 0);
        service = null;
    }

    @Override public void binderDied() {
        main.post(() -> {
            if (service != null && !service.getBinder().isBinderAlive()) lost(active);
        });
    }

    private void send(int what, long id) {
        Message msg = Message.obtain(null, what);
        msg.getData().putLong("id", id);
        msg.replyTo = observer;
        send(msg);
    }

    private void send(Message msg) {
        if (service == null) return;
        try {
            service.send(msg);
        } catch (RemoteException e) {
            // The Binder death notice ends the cast.
        }
    }

    void decide(long id, int kind, String text) {
        if (id == 0 || active != id) return;
        Message msg = Message.obtain(null, DECISION);
        Bundle data = msg.getData();
        data.putLong("id", id);
        data.putInt("kind", kind);
        data.putString("text", text);
        send(msg);
    }

    void bindLaunch(long id) {
        Launch pending = new Launch(id);
        boolean bound;
        try {
            bound = activity.bindService(new Intent(activity, ProjectionService.class),
                pending, Context.BIND_AUTO_CREATE);
        } catch (RuntimeException e) {
            activity.projectionFailed(id, e.toString());
            return;
        }
        launch = pending;
        if (!bound) pending.unavailable();
    }

    void cancelLaunch(long id) {
        if (launch != null && launch.id == id) unbindLaunch();
    }

    private void unbindLaunch() {
        Launch bound = launch;
        launch = null;
        activity.unbindService(bound);
    }

    void start(long id, Intent start) {
        boolean tv = start.hasExtra("tv");
        Launch bound = launch;
        if (!tv && (bound == null || bound.id != id || bound.binder == null)) {
            SoftscreenActivity.castStatus(id, "Screen sharing service unavailable", true, true);
            return;
        }
        unwatch();
        active = id;
        try {
            start.putExtra("observer", observer);
            if (tv) {
                if (activity.startForegroundService(start) == null) {
                    finish(id, "Screen sharing service unavailable", true);
                }
                return;
            }

            // Give the service its own socket before activity teardown can close the admission.
            int fd = SoftscreenActivity.duplicateAdmissionSocket(id);
            if (fd == -1) {
                finish(id, "Screen sharing admission closed", true);
                return;
            }
            ParcelFileDescriptor socket = ParcelFileDescriptor.adoptFd(fd);
            try {
                ProjectionService.launch(bound.binder, start, socket);
                SoftscreenActivity.admissionSubmitted(id);
            } finally {
                ProjectionService.closeSocket(socket);
            }
        } catch (RemoteException | RuntimeException e) {
            finish(id, e.toString(), true);
        }
    }

    private final class Launch implements ServiceConnection {
        private final long id;
        private IBinder binder;

        Launch(long id) {
            this.id = id;
        }

        @Override public void onServiceConnected(ComponentName name, IBinder binder) {
            if (launch != this) return;
            this.binder = binder;
            activity.chooseProjection(id);
        }

        @Override public void onServiceDisconnected(ComponentName name) { unavailable(); }
        @Override public void onBindingDied(ComponentName name) { unavailable(); }
        @Override public void onNullBinding(ComponentName name) { unavailable(); }

        private void unavailable() {
            if (launch != this) return;
            activity.projectionFailed(id, "Screen sharing service unavailable");
        }
    }

    // Returns whether this client tracks the cast. The service reports when
    // it releases the projection.
    boolean stop(long id) {
        if (id == 0 || active != id) return false;
        stopping = id;
        deliverStop(id);
        return true;
    }

    private void deliverStop(long id) {
        try {
            // Start commands arrive in order, so this stop cannot overtake the
            // start of a cast whose service has not run onStartCommand yet,
            // and the service answers it even when the cast already ended.
            activity.startService(new Intent(activity, ProjectionService.class)
                .setAction(ProjectionService.STOP).putExtra("id", id).putExtra("observer", observer));
        } catch (RuntimeException e) {
            send(STOP, id);
        }
    }

    // Stops the cast if the Activity finishes. Otherwise the service keeps
    // casting for the next viewer to reattach.
    void close(boolean finishing) {
        probing = false;
        if (launch != null) unbindLaunch();
        if (finishing && active != 0) deliverStop(active);
        main.removeCallbacksAndMessages(null);
        unwatch();
    }
}
