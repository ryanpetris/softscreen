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
import java.io.File;
import java.io.IOException;

// Tracks the service's cast for the viewer. The service runs start commands
// in the order Android accepts them, so only an OBSERVE answer to a query sent
// after a cast's start proves that the cast ended without reporting it. The
// death of the service process only prompts that query, because Android can
// deliver a start again to a new process.
final class ProjectionClient implements IBinder.DeathRecipient {
    static final int STOP = 2;
    static final int DECISION = 3;
    static final int MEASURE = 4;
    private final SoftscreenActivity activity;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Messenger observer;
    private final Runnable query = this::query;
    private final Runnable measure = this::measure;
    // The live service instance running the active cast.
    private Messenger service;
    private Launch launch;
    private long active;
    // Records Stop before the viewer posts work to the main thread.
    private volatile long stopping;
    // Whether the viewer still waits for the first definitive service state.
    private boolean probing;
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
            // A message a dead process sent before it died says nothing
            // about the cast now. The next answer does.
            Messenger known = service;
            if (!watch(msg.replyTo)) {
                query();
                return true;
            }
            probing = false;
            active = id;
            if (stopping == id) send(STOP, id);
            SoftscreenActivity.castUpdate(id, text, false, false, data.getInt("statusKind"));
            if (service != known) measure();
            return true;
        }
        // An OBSERVE answer naming no cast or another one.
        if (active != 0 && data.getLong("query") == active) {
            boolean asked = stopping == active;
            finish(active, asked ? "" : "Screen sharing service closed", !asked);
        } else if (id == 0 && probing) {
            probing = false;
            main.removeCallbacks(query);
            SoftscreenActivity.castStatus(0, "", true, false);
        }
        return true;
    }

    private void finish(long id, String text, boolean failed) {
        active = 0;
        unwatch();
        castReservation(activity, id).delete();
        SoftscreenActivity.castStatus(id, text, true, failed);
    }

    // Reports the service's cast, or its absence, once at viewer startup.
    void observe() {
        probing = true;
        query();
    }

    // Asks the service for its cast until the viewer knows the live instance
    // running its cast, or learns that none runs. The query repeats until
    // answered, which also covers a service process that dies before it
    // answers.
    private void query() {
        main.removeCallbacks(query);
        if (active != 0 && stopping == active) {
            if (deliverStop(active)) {
                main.postDelayed(query, 5000);
                return;
            }
        } else if (!probing && (active == 0 || service != null)) {
            return;
        }
        long delay = 5000;
        try {
            activity.startService(new Intent(activity, ProjectionService.class)
                .setAction(ProjectionService.OBSERVE).putExtra("id", active).putExtra("observer", observer));
        } catch (RuntimeException e) {
            // Android refuses service starts while the viewer is in the
            // background and no service runs.
            android.util.Log.w("Softscreen", "Cannot query the projection service", e);
            delay = 1000;
        }
        main.postDelayed(query, delay);
    }

    void setResumed(boolean resumed) {
        this.resumed = resumed;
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
            if (service == null || service.getBinder().isBinderAlive()) return;
            service = null;
            query();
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
            // A retry or the death notice queries the service again.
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

    private synchronized boolean reserve(long id) throws IOException {
        if (stopping == id) return false;
        if (!castReservation(activity, id).createNewFile()) {
            throw new IOException("Cannot reserve the cast stop file");
        }
        return true;
    }

    // Submit in the picker result callback so the activity can close the
    // admission on destruction only after the service takes its own socket.
    void start(long id, Intent consent, String admission, boolean audio) {
        if (stopping == id) {
            SoftscreenActivity.projectionCancelled(id);
            return;
        }
        Launch bound = launch;
        if (bound == null || bound.id != id || bound.binder == null) {
            SoftscreenActivity.castStatus(id, "Screen sharing service unavailable", true, true);
            return;
        }
        unwatch();
        active = id;
        main.removeCallbacks(query);
        try {
            int fd = SoftscreenActivity.duplicateAdmissionSocket(id);
            if (fd == -1) {
                finish(id, "Screen sharing admission closed", stopping != id);
                return;
            }
            ParcelFileDescriptor socket = ParcelFileDescriptor.adoptFd(fd);
            try {
                if (!reserve(id)) {
                    finish(id, "Sharing ended", false);
                    return;
                }
                Intent start = new Intent(activity, ProjectionService.class)
                    .putExtra("id", id).putExtra("consent", consent).putExtra("admission", admission)
                    .putExtra("audio", audio).putExtra("observer", observer);
                ProjectionService.launch(bound.binder, start, socket);
                SoftscreenActivity.admissionSubmitted(id);
            } finally {
                ProjectionService.closeSocket(socket);
            }
            // The service reports as soon as it takes the cast.
            main.postDelayed(query, 5000);
        } catch (IOException | RemoteException | RuntimeException e) {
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

    // Returns whether a cast with this ID is running. Its end arrives as a
    // finished status once the service releases the projection or the query
    // finds that the cast no longer runs.
    boolean stop(long id) {
        if (id == 0 || active != id) return false;
        stopping = id;
        query();
        return true;
    }

    private boolean deliverStop(long id) {
        try {
            // Start commands arrive in order, so this stop cannot overtake the
            // start of a cast whose service has not run onStartCommand yet,
            // and the service answers it even when the cast already ended.
            activity.startService(new Intent(activity, ProjectionService.class)
                .setAction(ProjectionService.STOP).putExtra("id", id).putExtra("observer", observer));
            return true;
        } catch (RuntimeException e) {
            send(STOP, id);
            return false;
        }
    }

    // Stops the cast if the Activity finishes or the viewer asked to stop it.
    // Otherwise the service keeps casting for the next viewer to reattach.
    void close(boolean finishing, long requested) {
        probing = false;
        if (launch != null) unbindLaunch();
        long id = finishing || stopping == active ? active : requested;
        if (id != 0 && active == id) {
            recordStop(id);
            deliverStop(id);
        }
        main.removeCallbacksAndMessages(null);
        unwatch();
    }

    static File castReservation(Context context, long id) {
        return new File(context.getNoBackupFilesDir(), "armed-cast-" + id);
    }

    // Record the Stop even if the viewer has not reached start yet.
    synchronized void recordStop(long id) {
        stopping = id;
        File reservation = castReservation(activity, id);
        if (!reservation.delete() && reservation.exists()) {
            android.util.Log.w("Softscreen", "Cannot remove the cast stop file");
        }
    }
}
