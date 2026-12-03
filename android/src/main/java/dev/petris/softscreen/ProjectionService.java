package dev.petris.softscreen;

import android.Manifest;
import android.app.Activity;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.content.res.Configuration;
import android.graphics.PixelFormat;
import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.media.Image;
import android.media.ImageReader;
import android.media.projection.MediaProjection;
import android.media.projection.MediaProjectionManager;
import android.os.Binder;
import android.os.Build;
import android.os.FileObserver;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.IBinder;
import android.os.Looper;
import android.os.Bundle;
import android.os.Message;
import android.os.Messenger;
import android.os.Parcel;
import android.os.ParcelFileDescriptor;
import android.os.RemoteException;
import android.util.DisplayMetrics;
import android.view.Display;
import android.widget.Toast;
import java.io.IOException;
import java.nio.ByteBuffer;

public final class ProjectionService extends Service {
    private static final String CHANNEL = "sharing";
    static final String STOP = "dev.petris.softscreen.STOP_CAST";
    static final String OBSERVE = "dev.petris.softscreen.OBSERVE_CAST";
    private static final String LAUNCH = "dev.petris.softscreen.LAUNCH_CAST";
    /** A report of measurements, as `status_parts` in the native code numbers it. */
    static final int STATS = 7;
    private static boolean media;

    private native String startSender(long id, String admission, int socket, boolean audio);
    private static native void stopSender(long id);
    private static native void senderDecision(long id, int kind, String text);
    private static native void videoFrame(long id, ByteBuffer rgba, int width, int height, int stride);
    static native void audioSamples(long id, ByteBuffer pcm, int bytes);

    private long id;
    private long queuedId;
    private ParcelFileDescriptor queuedSocket;
    private Messenger observer;
    private FileObserver stopObserver;
    private String status;
    private int statusKind;
    // The latest measurements of this cast. The viewer asks for them, because
    // messages to a frozen viewer pile up.
    private String stats;
    // The latest start command delivered. Stopping with it keeps the service
    // for any command Android has accepted but not delivered yet.
    private int lastStart;
    private final Handler main = new Handler(Looper.getMainLooper());
    private final Messenger controls = new Messenger(new Handler(Looper.getMainLooper(), message -> {
        Bundle data = message.getData();
        if (id != 0 && data.getLong("id") == id) {
            if (message.what == ProjectionClient.STOP) stopCast();
            else if (message.what == ProjectionClient.DECISION)
                senderDecision(id, data.getInt("kind"), data.getString("text", ""));
            else if (message.what == ProjectionClient.MEASURE && stats != null)
                publish(message.replyTo, id, stats, false, false, 0, STATS);
        }
        return true;
    }));
    private MediaProjection projection;
    private MediaProjection.Callback callback;
    private VirtualDisplay display;
    private VideoFrames frames;
    private PlaybackCapture playback;
    private final BroadcastReceiver screenOff = new BroadcastReceiver() {
        @Override public void onReceive(Context context, Intent intent) {
            end("Screen turned off", true);
        }
    };

    // Android rejects file descriptors in a service start Intent. The bound
    // call gives this process the socket before it submits the foreground start.
    @Override public IBinder onBind(Intent intent) {
        return new Binder() {
            @Override protected boolean onTransact(int code, Parcel data, Parcel reply, int flags)
                    throws RemoteException {
                if (code != FIRST_CALL_TRANSACTION) return super.onTransact(code, data, reply, flags);
                data.enforceInterface(LAUNCH);
                Intent start = Intent.CREATOR.createFromParcel(data);
                ParcelFileDescriptor socket = ParcelFileDescriptor.CREATOR.createFromParcel(data);
                boolean accepted = false;
                try {
                    submit(start, socket);
                    accepted = true;
                    reply.writeNoException();
                    return true;
                } finally {
                    if (!accepted) closeSocket(socket);
                }
            }
        };
    }

    static void launch(IBinder service, Intent start, ParcelFileDescriptor socket) throws RemoteException {
        Parcel data = Parcel.obtain();
        Parcel reply = Parcel.obtain();
        try {
            data.writeInterfaceToken(LAUNCH);
            start.writeToParcel(data, 0);
            socket.writeToParcel(data, 0);
            if (!service.transact(IBinder.FIRST_CALL_TRANSACTION, data, reply, 0)) {
                throw new IllegalStateException("Screen sharing service unavailable");
            }
            reply.readException();
        } finally {
            data.recycle();
            reply.recycle();
        }
    }

    private synchronized void submit(Intent start, ParcelFileDescriptor socket) {
        long request = start.getLongExtra("id", 0);
        if (request == 0 || queuedSocket != null) {
            throw new IllegalStateException("Cannot queue cast admission");
        }
        queuedId = request;
        queuedSocket = socket;
        try {
            if (startForegroundService(start.setClass(this, ProjectionService.class)) == null) {
                throw new IllegalStateException("Screen sharing service unavailable");
            }
        } catch (RuntimeException e) {
            queuedSocket = null;
            throw e;
        }
    }

    private synchronized ParcelFileDescriptor takeSocket(long request) {
        if (request != queuedId) return null;
        ParcelFileDescriptor socket = queuedSocket;
        queuedSocket = null;
        return socket;
    }

    static void closeSocket(ParcelFileDescriptor socket) {
        if (socket == null) return;
        try {
            socket.close();
        } catch (IOException e) {
            android.util.Log.w("Softscreen", "Cannot close cast admission socket", e);
        }
    }

    @Override public void onCreate() {
        super.onCreate();
        registerReceiver(screenOff, new IntentFilter(Intent.ACTION_SCREEN_OFF));
    }

    // Loads the sender on the first cast, so answering OBSERVE stays cheap.
    private void loadMedia() {
        if (media) return;
        System.loadLibrary("gstreamer_android");
        System.loadLibrary("softscreen");
        try {
            org.freedesktop.gstreamer.GStreamer.init(getApplicationContext());
        } catch (Exception e) {
            throw new IllegalStateException("Could not initialize GStreamer", e);
        }
        media = true;
    }

    // Every report carries this instance's controls, whose death tells the
    // viewer to query the service again.
    private void publish(Messenger target, long id, String text, boolean finished, boolean failed) {
        publish(target, id, text, finished, failed, 0, statusKind);
    }

    private void publish(Messenger target, long id, String text, boolean finished, boolean failed, long query, int kind) {
        if (target == null) return;
        Bundle data = new Bundle();
        data.putLong("id", id);
        data.putString("message", text);
        if (!finished && id != 0 && id == this.id) data.putInt("statusKind", kind);
        data.putBoolean("finished", finished);
        data.putBoolean("failed", failed);
        data.putLong("query", query);
        Message message = Message.obtain();
        message.setData(data);
        message.replyTo = controls;
        try {
            target.send(message);
        } catch (RemoteException ignored) {
            // A recreated viewer subscribes with its own Messenger.
        }
    }

    public void report(long request, String message, boolean finished, boolean failed) {
        report(request, message, finished, failed, 0);
    }

    public void report(long request, String message, boolean finished, boolean failed, int kind) {
        main.post(() -> {
            if (id != request) return;
            if (finished) {
                String reason = !failed && message.isEmpty() && statusKind == 0 ? status : message;
                end(reason, failed);
            } else if (kind == STATS) {
                stats = message;
            } else {
                // Only a cast that pairs again prompts, and it starts over.
                if (kind != 0) stats = null;
                status = message;
                statusKind = kind;
                publish(observer, id, status, false, false);
            }
        });
    }

    private Notification notification(long id) {
        getSystemService(NotificationManager.class).createNotificationChannel(
            new NotificationChannel(CHANNEL, "Screen Sharing", NotificationManager.IMPORTANCE_LOW));
        Intent stop = new Intent(this, ProjectionService.class).setAction(STOP).putExtra("id", id);
        PendingIntent action = PendingIntent.getService(this, (int) id, stop, PendingIntent.FLAG_IMMUTABLE);
        return new Notification.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.ic_menu_share).setContentTitle("Sharing Screen")
            .setOngoing(true).addAction(new Notification.Action.Builder(null, "Stop", action).build())
            .build();
    }

    private void watchStop(long request) {
        String name = ProjectionClient.castReservation(this, request).getName();
        stopObserver = new FileObserver(getNoBackupFilesDir(), FileObserver.DELETE) {
            @Override public void onEvent(int event, String path) {
                if (name.equals(path)) {
                    main.post(() -> stopIfRecorded(request));
                }
            }
        };
        stopObserver.startWatching();
    }

    private boolean stopIfRecorded(long request) {
        if (request == 0 || id != request) return false;
        if (ProjectionClient.castReservation(this, request).exists()) return false;
        stopCast();
        return true;
    }

    @Override @SuppressWarnings("deprecation")
    public int onStartCommand(Intent intent, int flags, int startId) {
        lastStart = startId;
        long request = intent == null ? 0 : intent.getLongExtra("id", 0);
        Messenger caller = intent == null ? null : intent.getParcelableExtra("observer");
        if (intent == null || STOP.equals(intent.getAction())) {
            boolean running = id == request;
            if (running || id == 0) stopCast();
            // Start commands run in the order Android accepts them, so the
            // start of the named cast already ran here or in a process that
            // has since died. A cast this service does not run has ended.
            if (!running) publish(caller, request, "", true, false);
            return START_NOT_STICKY;
        }

        if (OBSERVE.equals(intent.getAction())) {
            observer = caller;
            stopIfRecorded(id);
            // Any cast start sent before this query has already set the ID.
            // ID 0 tells the viewer that no cast is running.
            publish(caller, id, id == 0 ? "" : status, false, false, request, statusKind);
            if (id == 0) stopSelfResult(startId);
            return START_NOT_STICKY;
        }

        ParcelFileDescriptor socket = takeSocket(request);
        if (id != 0) {
            closeSocket(socket);
            if (id != request) ProjectionClient.castReservation(this, request).delete();
            publish(caller, request, "Another cast is already running", true, true);
            return START_NOT_STICKY;
        }
        observer = caller;
        status = "Preparing capture";
        statusKind = 0;
        stats = null;
        id = request;
        try (ParcelFileDescriptor held = socket) {
            // Android requires the foreground state even for a start the
            // service refuses.
            startForeground(1, notification(id), ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION);
            // The viewer reserves the file before submitting the start. Watch
            // before checking so a deletion on either side is seen.
            watchStop(request);
            if (stopIfRecorded(request)) return START_NOT_STICKY;
            if ((flags & START_FLAG_RETRY) != 0) {
                // A process that died while taking this cast spent its
                // consent, and the viewer may have settled the cast since.
                end("Screen sharing service closed", true);
                return START_NOT_STICKY;
            }
            if (held == null) throw new IllegalStateException("Missing cast admission socket");
            publish(observer, id, status, false, false);
            loadMedia();
            Intent consent = intent.getParcelableExtra("consent");
            projection = getSystemService(MediaProjectionManager.class)
                .getMediaProjection(Activity.RESULT_OK, consent);
            if (projection == null) throw new IllegalStateException("Screen sharing permission expired");
            callback = new MediaProjection.Callback() {
                @Override public void onStop() {
                    if (id == request) end("Screen sharing stopped", true);
                }

                @Override public void onCapturedContentResize(int width, int height) {
                    if (id == request) resize(width, height);
                }
            };
            projection.registerCallback(callback, new Handler(Looper.getMainLooper()));
            if (intent.getBooleanExtra("audio", false)) playback = PlaybackCapture.start(id, projection, () -> report(request, "Playback capture stopped", true, true));
            String admission = intent.getStringExtra("admission");
            intent.removeExtra("admission");
            if (admission == null) throw new IllegalStateException("Missing cast admission");
            if (stopIfRecorded(request)) return START_NOT_STICKY;
            String error = startSender(id, admission, held.detachFd(), playback != null);
            if (error != null) throw new IllegalStateException(error);
            DisplayMetrics metrics = displayMetrics();
            frames = new VideoFrames(id);
            frames.resize(metrics.widthPixels, metrics.heightPixels);
            display = projection.createVirtualDisplay("Softscreen", metrics.widthPixels,
                metrics.heightPixels, metrics.densityDpi, DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                frames.reader.getSurface(), null, null);
            if (display == null) throw new IllegalStateException("Cannot create capture display");
            if (Build.VERSION.SDK_INT >= 33 &&
                    checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                Toast.makeText(this, "Notifications are off. To end sharing, open Softscreen and press Stop under Cast.",
                    Toast.LENGTH_LONG).show();
            }
        } catch (IOException | RuntimeException e) {
            end(e.toString(), true);
        }
        return START_NOT_STICKY;
    }

    @SuppressWarnings("deprecation")
    private DisplayMetrics displayMetrics() {
        DisplayMetrics metrics = new DisplayMetrics();
        getSystemService(DisplayManager.class).getDisplay(Display.DEFAULT_DISPLAY).getRealMetrics(metrics);
        return metrics;
    }

    @Override public void onConfigurationChanged(Configuration config) {
        super.onConfigurationChanged(config);
        if (Build.VERSION.SDK_INT < 34 && display != null) {
            DisplayMetrics metrics = displayMetrics();
            resize(metrics.widthPixels, metrics.heightPixels);
        }
    }

    private void resize(int width, int height) {
        if (display == null || width <= 0 || height <= 0 ||
                (frames.reader.getWidth() == width && frames.reader.getHeight() == height)) return;
        try {
            display.setSurface(null);
            frames.resize(width, height);
            display.resize(width, height, displayMetrics().densityDpi);
            display.setSurface(frames.reader.getSurface());
        } catch (RuntimeException e) {
            end(e.toString(), true);
        }
    }

    private void stopCast() {
        end("Sharing ended", false);
    }

    private void end(String message, boolean failed) {
        releaseCapture(message, failed);
        stopForeground(STOP_FOREGROUND_REMOVE);
        stopSelfResult(lastStart);
    }

    public void releaseSource(long request) {
        main.post(() -> {
            if (id == request) releaseMedia();
        });
    }

    private void releaseMedia() {
        if (playback != null) playback.close();
        if (display != null) display.release();
        if (frames != null) frames.close();
        if (projection != null) {
            if (callback != null) projection.unregisterCallback(callback);
            projection.stop();
        }
        playback = null;
        display = null;
        frames = null;
        projection = null;
        callback = null;
    }

    private void releaseCapture(String message, boolean failed) {
        long request = id;
        id = 0;
        if (stopObserver != null) {
            stopObserver.stopWatching();
            stopObserver = null;
        }
        if (request != 0) ProjectionClient.castReservation(this, request).delete();
        releaseMedia();
        if (request != 0) {
            if (media) stopSender(request);
            publish(observer, request, message, true, failed);
        }
    }

    @Override public void onDestroy() {
        synchronized (this) {
            closeSocket(queuedSocket);
            queuedSocket = null;
        }
        unregisterReceiver(screenOff);
        releaseCapture("Screen sharing service closed", true);
        super.onDestroy();
    }

    // A static screen may produce no new images while the receiver is approving the cast.
    // Repeat its last frame at the negotiated rate once the pipeline starts.
    private final class VideoFrames implements Runnable {
        private final long request;
        private final HandlerThread thread = new HandlerThread("projection-frames");
        private final Handler handler;
        private ImageReader reader;

        VideoFrames(long request) {
            this.request = request;
            thread.start();
            handler = new Handler(thread.getLooper());
        }

        synchronized void resize(int width, int height) {
            handler.removeCallbacks(this);
            if (reader != null) reader.close();
            reader = ImageReader.newInstance(width, height, PixelFormat.RGBA_8888, 2);
            handler.post(this);
        }

        @Override public synchronized void run() {
            if (reader == null) return;
            long next = android.os.SystemClock.uptimeMillis() + 33;
            try (Image image = reader.acquireLatestImage()) {
                if (image == null) {
                    videoFrame(request, null, reader.getWidth(), reader.getHeight(), 0);
                } else {
                    Image.Plane plane = image.getPlanes()[0];
                    if (plane.getPixelStride() != 4) throw new IllegalStateException("Unsupported RGBA layout");
                    videoFrame(request, plane.getBuffer(), image.getWidth(),
                        image.getHeight(), plane.getRowStride());
                }
                handler.postAtTime(this, next);
            } catch (RuntimeException e) {
                new Handler(Looper.getMainLooper()).post(() -> {
                    if (id == request) end(e.toString(), true);
                });
            }
        }

        synchronized void close() {
            handler.removeCallbacks(this);
            if (reader != null) reader.close();
            reader = null;
            thread.quitSafely();
        }
    }
}
