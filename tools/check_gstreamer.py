"""Load the GStreamer factories used by the Linux package."""
import subprocess

ELEMENTS = (
    "webrtcbin", "nicesrc", "nicesink", "dtlssrtpdec", "dtlssrtpenc",
    "srtpdec", "srtpenc", "rtpbin", "rtpvp8depay", "queue", "vp8dec",
    "rtpopusdepay", "opusdec", "audioconvert", "capsfilter", "appsink",
    "appsrc", "pipewiresrc", "videocrop", "videoscale", "videoconvert", "vp8enc", "rtpvp8pay",
    "audioresample", "opusenc", "rtpopuspay",
    "videorate", "h264parse", "aacparse", "mpegtsmux",
)


def check():
    for element in ELEMENTS:
        subprocess.run(["gst-inspect-1.0", element], stdout=subprocess.DEVNULL, check=True)
    features = subprocess.check_output(["gst-inspect-1.0", "--plugin", "pipewire"], text=True)
    if "pipewiredeviceprovider:" not in features:
        raise ValueError("Missing GStreamer PipeWire device provider")


if __name__ == "__main__":
    check()
