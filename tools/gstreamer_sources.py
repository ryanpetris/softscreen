"""Source inputs for the bundled components of the official GStreamer SDK."""
SDK_VERSION = "1.28.9"
CERBERO = f"https://gitlab.freedesktop.org/gstreamer/cerbero/-/archive/{SDK_VERSION}/cerbero-{SDK_VERSION}.tar.gz"
CERBERO_SHA256 = "9828ad201be3a6a81ba8478e98c3262df656ea1b4e4fdb66fc25fd474408359b"

# The release recipes pin each tarball by SHA-256. The Android JNI template
# is part of Cerbero itself, under data/ndk-build.
SOURCES = {
    "glib": (
        "2.82.4", "https://download.gnome.org/sources/glib/2.82/glib-2.82.4.tar.xz",
        "37dd0877fe964cd15e9a2710b044a1830fb1bd93652a6d0cb6b8b2dff187c709",
    ),
    "gst-android-1.0": ("0.1", CERBERO, CERBERO_SHA256),
    "gst-plugins-bad-1.0": (
        SDK_VERSION, "https://gstreamer.freedesktop.org/src/gst-plugins-bad/gst-plugins-bad-1.28.9.tar.xz",
        "4a4e0b7bf84f868378c48f143a7ac3a98923b488a5b74f1a35ba46bc3c43f6b1",
    ),
    "gst-plugins-base-1.0": (
        SDK_VERSION, "https://gstreamer.freedesktop.org/src/gst-plugins-base/gst-plugins-base-1.28.9.tar.xz",
        "c1fda668b520e6aef763c0eb962c032c9fe52bce322e8b00c69b4e9e847bddc1",
    ),
    "gst-plugins-good-1.0": (
        SDK_VERSION, "https://gstreamer.freedesktop.org/src/gst-plugins-good/gst-plugins-good-1.28.9.tar.xz",
        "e518cd97483706a252e95e60312a22d23dec6f5e7673af6f5bde719c3a9ca7f4",
    ),
    "gstreamer-1.0": (
        SDK_VERSION, "https://gstreamer.freedesktop.org/src/gstreamer/gstreamer-1.28.9.tar.xz",
        "6dbf744f583131a34845cc641e803843766a9ba80ce00378a9043fd6d8d5fb38",
    ),
    "libffi": (
        "3.2.9999.5", "https://gitlab.freedesktop.org/gstreamer/meson-ports/libffi/-/archive/meson-3.2.9999.5/libffi-meson-3.2.9999.5.tar.bz2",
        "b4d403932a8860589e571300e807e40bb4f7d9d2630c8ec19c29fb9e7b0fd227",
    ),
    "libiconv": (
        "1.15", "https://ftp.gnu.org/gnu/libiconv/libiconv-1.15.tar.gz",
        "ccf536620a45458d26ba83887a983b96827001e92a13847b45e4925cc8913178",
    ),
    "libnice": (
        "0.1.24", "https://libnice.freedesktop.org/releases/libnice-0.1.24.tar.gz",
        "cfb5e8e778534f2f5b3c6f4958a1eb057c6b95c537c0f100817a537cf5d64fcc",
    ),
    "libsrtp": (
        "2.8.0", "https://github.com/cisco/libsrtp/archive/v2.8.0.tar.gz",
        "d123dcff5c56d4f1a9006f2b311ea99a85016cbf3bb24b1007885d422237db85",
    ),
    "libvpx": (
        "v1.14.1", "https://github.com/webmproject/libvpx/archive/v1.14.1.tar.gz",
        "901747254d80a7937c933d03bd7c5d41e8e6c883e0665fadcb172542167c7977",
    ),
    "openh264": (
        "2.6.0", "https://github.com/cisco/openh264/archive/v2.6.0.tar.gz",
        "558544ad358283a7ab2930d69a9ceddf913f4a51ee9bf1bfb9e377322af81a69",
    ),
    "openssl": (
        "3.5.0", "https://github.com/openssl/openssl/releases/download/openssl-3.5.0/openssl-3.5.0.tar.gz",
        "344d0a79f1a9b08029b0744e2cc401a43f9c90acd1044d09a530b4885a8e9fc0",
    ),
    "opus": (
        "1.5.2", "https://downloads.xiph.org/releases/opus/opus-1.5.2.tar.gz",
        "65c1d2f78b9f2fb20082c38cbe47c951ad5839345876e46941612ee87f9a7ce1",
    ),
    "orc": (
        "0.4.42", "https://gstreamer.freedesktop.org/src/orc/orc-0.4.42.tar.xz",
        "7ec912ab59af3cc97874c456a56a8ae1eec520c385ec447e8a102b2bd122c90c",
    ),
    "pcre2": (
        "10.42", "https://github.com/PhilipHazel/pcre2/releases/download/pcre2-10.42/pcre2-10.42.tar.bz2",
        "8d36cd8cb6ea2a4c2bb358ff6411b0c788633a2a45dabbf1aeb4b701d1b5e840",
    ),
    "proxy-libintl": (
        "0.5", "https://github.com/frida/proxy-libintl/archive/refs/tags/0.5.tar.gz",
        "f7a1cbd7579baaf575c66f9d99fb6295e9b0684a28b095967cfda17857595303",
    ),
    "vo-aacenc": (
        "0.1.3", "https://download.sourceforge.net/opencore-amr/vo-aacenc-0.1.3.tar.gz",
        "e51a7477a359f18df7c4f82d195dab4e14e7414cbd48cf79cc195fc446850f36",
    ),
    "zlib": (
        "1.3.1", "https://zlib.net/fossils/zlib-1.3.1.tar.gz",
        "9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23",
    ),
}


def provenance(name, version):
    expected, source, sha256 = SOURCES[name]
    if version != expected:
        raise ValueError(f"Expected {name} {expected} in GStreamer {SDK_VERSION}, found {version}")
    return {"version": version, "source": source, "source_sha256": sha256,
            "recipe_archive": CERBERO, "recipe_archive_sha256": CERBERO_SHA256,
            "recipe_path": f"cerbero-{SDK_VERSION}/recipes/{name}.recipe"}
