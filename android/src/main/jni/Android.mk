LOCAL_PATH := $(call my-dir)

GSTREAMER_PLUGINS := coreelements app webrtc nice dtls srtp rtpmanager rtp vpx opus audioconvert audioresample videoconvertscale
GSTREAMER_PLUGINS += videorate openh264 videoparsersbad voaacenc audioparsers mpegtsmux
GSTREAMER_INCLUDE_FONTS := no
GSTREAMER_INCLUDE_CA_CERTIFICATES := no
include $(GSTREAMER_ROOT)/share/gst-android/ndk-build/gstreamer-1.0.mk
