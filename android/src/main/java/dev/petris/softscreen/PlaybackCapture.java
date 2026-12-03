package dev.petris.softscreen;

import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioPlaybackCaptureConfiguration;
import android.media.AudioRecord;
import android.media.projection.MediaProjection;
import android.util.Log;
import java.nio.ByteBuffer;

final class PlaybackCapture {
    private final AudioRecord record;
    private volatile boolean closed;

    private PlaybackCapture(AudioRecord record) { this.record = record; }

    static PlaybackCapture start(long id, MediaProjection projection, Runnable ended) {
        AudioRecord record = null;
        try {
            AudioFormat format = new AudioFormat.Builder().setSampleRate(48000)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO).setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .build();
            AudioPlaybackCaptureConfiguration capture = new AudioPlaybackCaptureConfiguration.Builder(projection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA).addMatchingUsage(AudioAttributes.USAGE_GAME)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN).build();
            int min = AudioRecord.getMinBufferSize(48000, AudioFormat.CHANNEL_IN_STEREO,
                AudioFormat.ENCODING_PCM_16BIT);
            record = new AudioRecord.Builder().setAudioFormat(format).setAudioPlaybackCaptureConfig(capture)
                .setBufferSizeInBytes(Math.max(min, 7680)).build();
            record.startRecording();
            if (record.getRecordingState() != AudioRecord.RECORDSTATE_RECORDING)
                throw new IllegalStateException("Cannot start playback capture");
            PlaybackCapture playback = new PlaybackCapture(record);
            new Thread(() -> playback.read(id, ended), "projection-audio").start();
            return playback;
        } catch (RuntimeException e) {
            if (record != null) record.release();
            Log.w("Softscreen", "Playback audio unavailable", e);
            return null;
        }
    }

    private void read(long id, Runnable ended) {
        ByteBuffer pcm = ByteBuffer.allocateDirect(3840);
        try {
            while (!closed) {
                int count = record.read(pcm, pcm.capacity(), AudioRecord.READ_BLOCKING);
                if (count < 0) {
                    if (!closed) ended.run();
                    break;
                }
                if (count != 0 && !closed) ProjectionService.audioSamples(id, pcm, count);
            }
        } finally {
            synchronized (this) {
                closed = true;
                record.release();
            }
        }
    }

    synchronized void close() {
        if (!closed) {
            closed = true;
            try {
                record.stop();
            } catch (IllegalStateException e) {
                Log.w("Softscreen", "Playback capture has already stopped", e);
            }
        }
    }
}
