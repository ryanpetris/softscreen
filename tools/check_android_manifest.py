"""Check the manifest printed by apkanalyzer for the release APK."""
import sys
from xml.etree import ElementTree


def check(manifest):
    android = "{http://schemas.android.com/apk/res/android}"
    name = android + "name"
    permissions = {item.get(name) for item in manifest.findall("uses-permission")}
    for permission in ("FOREGROUND_SERVICE", "FOREGROUND_SERVICE_MEDIA_PROJECTION",
                       "RECORD_AUDIO", "POST_NOTIFICATIONS"):
        if "android.permission." + permission not in permissions:
            raise ValueError(f"Missing Android permission: {permission}")
    microphone = manifest.find(f"uses-feature[@{name}='android.hardware.microphone']")
    if microphone is None or microphone.get(android + "required") != "false":
        raise ValueError("Playback capture must allow devices without a microphone")
    service = manifest.find(f"application/service[@{name}='dev.petris.softscreen.ProjectionService']")
    if service is None or service.get(android + "exported") != "false":
        raise ValueError("Missing private projection service")
    if service.get(android + "process") != ":cast" or service.get(android + "stopWithTask") != "true":
        raise ValueError("Expected the projection service to own the cast until task removal")
    # apkanalyzer renders the compiled mediaProjection flag as a hexadecimal integer.
    if service.get(android + "foregroundServiceType") not in {"0x20", "mediaProjection"}:
        raise ValueError("Expected the mediaProjection foreground service type")


if __name__ == "__main__":
    check(ElementTree.parse(sys.stdin).getroot())
