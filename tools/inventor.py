#!/usr/bin/env python3
"""
Inventor - turn a song into a Rec Room invention and put it on the name server.

The Python sibling of the Inventor app: the same .htr audio blob and .inv invention the app builds,
made without Android. Audio is decoded with ffmpeg (any format it reads) to 24 kHz mono and encoded
with libopus exactly like the app (40 ms packets, 96 kbps, unconstrained VBR), then written into a real
saved invention and uploaded. Nothing is published unless --publish is given.

    python3 inventor.py                                           # the window
    python3 inventor.py song.mp3                                  # build only, files in ./out
    python3 inventor.py song.mp3 -n "My Song" --kind chip
    python3 inventor.py song.mp3 -n "My Song" --kind sampler --ns ns.recflare.net -u 12 -p secret
    python3 inventor.py *.mp3 -n "My Song" --kind chip -u 12 -p secret --delay 10

The invention is stamped with the old save versions the app uses (room data 29, circuit 13), which is
what makes the Sample Audio chip and the Audio Sampler spawn upright and silent in current rooms:
the chip node is pre-flipped about the board's horizontal axis, and the sampler's pose is written as
the old DEPRECATED_rotation Euler angles (90, 185.740356) rather than a quaternion.

Needs: ffmpeg on PATH, libopus (libopus.so.0 / libopus.dylib), Python 3.8+. Pillow is optional and only
used to convert or shrink a picture that is not already a JPEG.
"""

from __future__ import annotations

import argparse
import base64
import ctypes
import ctypes.util
import getpass
import hashlib
import hmac
import io
import json
import os
import queue
import re
import shutil
import struct
import subprocess
import sys
import threading
import time
import traceback
import urllib.error
import urllib.parse
import urllib.request
import uuid

try:
    import tkinter as tk
    from tkinter import filedialog, font as tkfont, messagebox, scrolledtext, ttk
except ImportError:          # the command line still works without tkinter
    tk = None

NAME = "Inventor"
VERSION = "1.0"

USER_AGENT = "BestHTTP"
FILETYPE_HTR, FILETYPE_IMAGE, FILETYPE_INV = 2, 3, 5
SAVED_IMAGE_INVENTION = 5
CLIENT_VERSION = "20210804"
BUILD_KEY = "YC8jV6QoVvH/btk0tCqfXoe1KnuKcFlUgD119SDsheM="
DEFAULT_DESCRIPTION = "Imported audio."
RECFLARE_DOMAIN = "recflare.net"
RECFLARE_NAME_MAX = 40
DEFAULT_IMAGE_NAME = "2026-11-15/3ba5576e-7233-473e-9a05-c9c130d31e04"

RATE = 24000
FRAME = 960                       # 40 ms at 24 kHz
COMPLEXITY = 6
SAVE_VERSION = 9
MAX_PICTURE = 32 * 1024 * 1024
ASK_TWO_FACTOR = None             # the window sets this so the login asks there instead of the terminal

ROOM_DATA_VERSION = 29
CIRCUIT_SERIALIZATION_VERSION = 13

# ---------------------------------------------------------------- the two template inventions
# Generated from the real saves the app carries; see Templates.java.
SAMPLER_B64 = (
    "CCYSngEKEAmxuT5oXtZMqEIfYsNLqodKAFIdCgAtAACAPzIUDRauR6MVFq5HIx30BDW/JfQENT9aEgoQYKezzJrD"
    "MUyr2eCGsoP1aXIEGAFyAHoNCgsKCXNhbXBsZXJ2MbIBAMoBAgh/6gE3CjMyMDI2LTExLTEzLzI5YjBlYzNiLWVk"
    "YzAtNGJiYS1iMTFlLTI2OTdkYzZhNTEyOC5odHIgAiJZClcKEPP9RAqeAAFPod04Z6W4HE0aHhB+IhCQBhakaEzC"
    "QL1RtmX3H869MggIfhB/GAggCCIjEH8iEKBwq8ZSx2pGgHACl0JlVVYyCAh+EH8YCCAIigECEAEqBgoECgA4ATIP"
    "DQA59j0VAKpgPh0AQAk9QoABCHMSADJ6Ch4KDgoKgICAgICAgICAARgBEgr///////////8BGgASAQAaAQAiIAoM"
    "CgIKABICCgAaAgoAKgA6AEoAWgBqAHoAigEAmgEAKgAyAEIAUgBiAHoGCgAiAEoAggEGCgAqADoAigEECgAiAJIB"
    "AgoAmgECCgCiAQCyAQBQjQFgBA=="
)
CHIP_B64 = (
    "CCYqBgoECgA4AULoAwhoEqcBWqQBQg4SABoKFULG4zwlqOZ/v1oAYhIKEL9o64bD63RfvH2IJIFop85qEgoQJVi0"
    "LIXzT0GaZSQllj+nILAH////////////AdoHWwovMjAyNi0xMC0xNi9iMGFiMDRhYS1kNDA5LTQ0YmQtODEzMS1j"
    "MTk5YWVhNDhjOTgtH4UDQzIjb25lIGxpdHRsZSBwaWdlb24gc2l0dGluZyBpbiBhIHRyZWUyugEKHgoOCgqAgICA"
    "gICAgIABGAESCv///////////wEaABIBABoBACJgCjQKAgoAEhUKDgoKgICAgICAgICAARgBEgEAGgAaFwoOCgqA"
    "gICAgICAgIABGAESABoDCgEAEgLKBRoBACISChC/aOuGw+t0X7x9iCSBaKfOKgA6AEoAWgBqAHoAigEAKgAyAEIA"
    "UgBiAHoGCgAiAEoAggEGCgAqADoAigEECgAiAJIBAgoAmgECCgCiAQCyAQA6fQhoEgAydwoeCg4KCoCAgICAgICA"
    "gAEYARIK////////////ARoAEgEAGgEAIh0KDAoCCgASAgoAGgIKACoAOgBKAFoAagB6AIoBACoAMgBCAFIAYgB6"
    "BgoAIgBKAIIBBgoAKgA6AIoBBAoAIgCSAQIKAJoBAgoAogEAsgEAUHtgBA=="
)

SAMPLER_CIRCUIT_IDS = (
    "f3fd440a9e00014fa1dd3867a5b81c4d",
    "900616a4684cc240bd51b665f71fcebd",
    "a070abc652c76a468070029742655556",
)
CHIP_NODE_ID = "bf68eb86c3eb745fbc7d88248168a7ce"


# ------------------------------------------------------------------------------------ errors
class Fail(Exception):
    """A problem to show the person (bad input, server refusal, no network) or a two-factor challenge."""

    NO_2FA, TOTP_REQUIRED, EMAIL_REQUIRED, CODE_WRONG = range(4)

    def __init__(self, message, network=False, two_factor=NO_2FA, emailed=False):
        super().__init__(message)
        self.network = network
        self.two_factor = two_factor
        self.emailed = emailed


# ------------------------------------------------------------------------------------ protobuf
class Proto:
    """Minimal protobuf wire format: enough to patch the templates and to write the .htr."""

    @staticmethod
    def _varint(buf, i):
        result = shift = 0
        while True:
            if i >= len(buf) or shift > 63:
                raise ValueError("bad varint")
            b = buf[i]
            i += 1
            result |= (b & 0x7F) << shift
            if not b & 0x80:
                return result, i
            shift += 7

    @staticmethod
    def parse(buf):
        """[(number, wire type, value)]; value is an int for varints and bytes otherwise."""
        out = []
        i = 0
        while i < len(buf):
            key, i = Proto._varint(buf, i)
            num, wt = key >> 3, key & 7
            if wt == 0:
                value, i = Proto._varint(buf, i)
                out.append((num, wt, value))
            elif wt in (1, 5):
                n = 8 if wt == 1 else 4
                if i + n > len(buf):
                    raise ValueError("truncated fixed field")
                out.append((num, wt, buf[i:i + n]))
                i += n
            elif wt == 2:
                length, i = Proto._varint(buf, i)
                if i + length > len(buf):
                    raise ValueError("truncated length-delimited field")
                out.append((num, wt, buf[i:i + length]))
                i += length
            else:
                raise ValueError("unsupported wire type %d" % wt)
        return out

    @staticmethod
    def write_varint(n):
        out = bytearray()
        while n & ~0x7F:
            out.append((n & 0x7F) | 0x80)
            n >>= 7
        out.append(n)
        return bytes(out)

    @staticmethod
    def serialize(fields):
        out = bytearray()
        for num, wt, value in fields:
            out += Proto.write_varint((num << 3) | wt)
            if wt == 0:
                out += Proto.write_varint(value)
            elif wt == 2:
                out += Proto.write_varint(len(value)) + value
            else:
                out += value
        return bytes(out)

    @staticmethod
    def varint(num, value):
        return (num, 0, value)

    @staticmethod
    def bytes(num, value):
        return (num, 2, value)

    @staticmethod
    def float32(num, value):
        return (num, 5, struct.pack("<f", value))


def utf8(text):
    return (text or "").encode("utf-8")


def new_guid():
    return uuid.uuid4().bytes


def replace_all(buf, old, new):
    """Replace every occurrence of old (same-length or not) with new."""
    return buf.replace(old, new) if old else buf


# ------------------------------------------------------------------------------------- the .htr
def packet_samples_48k(pkt):
    """Samples at 48 kHz an Opus packet decodes to, from its TOC byte."""
    toc = pkt[0] & 0xFF
    cfg, code = toc >> 3, toc & 3
    if cfg < 12:
        per = (480, 960, 1920, 2880)[cfg % 4]
    elif cfg < 16:
        per = 960 if cfg % 2 else 480
    else:
        per = (120, 240, 480, 960)[cfg % 4]
    frames = 1 if code == 0 else (2 if code in (1, 2) else (pkt[1] & 0x3F))
    return per * frames


class Htr:
    def __init__(self, data, samples):
        self.data = data
        self.samples = samples
        self.seconds = samples / float(RATE)

    @staticmethod
    def build(packets, creator_id, kbps):
        samples48 = 0
        sizes = bytearray()
        for p in packets:
            samples48 += packet_samples_48k(p)
            sizes += Proto.write_varint(len(p))
        samples = samples48 // 2
        audio = [
            Proto.varint(1, 1),                                  # channels
            Proto.varint(2, RATE),                               # sample_rate
            Proto.varint(3, samples),                            # sample_count
            Proto.varint(10, 1),                                 # format = OPUS
            Proto.bytes(12, b"".join(packets)),                  # compressed_data
            Proto.float32(13, kbps * 1000.0),                    # compressed_bitrate
            Proto.bytes(14, bytes(sizes)),                       # compressed_packet_sizes (packed)
        ]
        top = []
        if creator_id:
            top.append(Proto.varint(1, creator_id))
        top.append(Proto.float32(2, samples / float(RATE)))
        top.append(Proto.bytes(3, Proto.serialize(audio)))
        return Htr(Proto.serialize(top), samples)

    def check(self, packets):
        """Re-read what was written and compare, so a corrupt blob never goes up."""
        audio = None
        for num, wt, value in Proto.parse(self.data):
            if num == 3 and wt == 2:
                audio = value
        count = rate = fmt = -1
        sizes_packed = compressed = None
        for num, wt, value in Proto.parse(audio):
            if num == 3:
                count = value
            elif num == 2:
                rate = value
            elif num == 10:
                fmt = value
            elif num == 12:
                compressed = value
            elif num == 14:
                sizes_packed = value
        total = n = i = 0
        while i < len(sizes_packed):
            size = shift = 0
            while True:
                c = sizes_packed[i]
                i += 1
                size |= (c & 0x7F) << shift
                if not c & 0x80:
                    break
                shift += 7
            if n >= len(packets) or len(packets[n]) != size:
                raise Fail("internal check failed: packet sizes differ")
            total += size
            n += 1
        if (n != len(packets) or total != len(compressed) or count != self.samples
                or rate != RATE or fmt != 1):
            raise Fail("internal check failed: the written .htr does not match the encoded audio")


# ---------------------------------------------------------------------------------- the .inv
def _edit(buf, field, fn):
    """Re-serialize buf with fn applied to its first length-delimited field."""
    out, done = [], False
    for num, wt, value in Proto.parse(buf):
        if num == field and wt == 2 and not done:
            out.append((num, wt, fn(value)))
            done = True
        else:
            out.append((num, wt, value))
    if not done:
        raise ValueError("template has no field %d" % field)
    return Proto.serialize(out)


def _reference_circuit(root):
    out = []
    for num, wt, value in Proto.parse(root):
        if num == 1 and wt == 0:
            out.append(Proto.varint(1, CIRCUIT_SERIALIZATION_VERSION))
        elif num == 7 and wt == 2:
            out.append((7, 2, _reference_circuit(value)))
        else:
            out.append((num, wt, value))
    return Proto.serialize(out)


def reference(template):
    """The template stamped at the reference save's versions: room 29, circuit 13, no newer fields."""
    out = []
    for num, wt, value in Proto.parse(template):
        if num == 1 and wt == 0:
            out.append(Proto.varint(1, ROOM_DATA_VERSION))
        elif num == 10 and wt == 0:
            continue                                             # persisted_room_version: not in that save
        elif num == 12 and wt == 0:
            continue                                             # super_room_version: not in that save
        elif num == 8 and wt == 2:
            out.append((num, wt, _reference_circuit(value)))
        else:
            out.append((num, wt, value))
    return Proto.serialize(out)


def _counter_flip(quat):
    """
    Pre-multiply a CircuitsQuatData (x=1, y=2, z=3, w=4) by the 180-degree flip the old circuit version
    applies to a chip board: (x,y,z,w) -> (w, -z, y, -x).
    """
    x = y = z = w = 0.0
    for num, wt, value in Proto.parse(quat):
        if wt != 5 or len(value) != 4:
            continue
        v = struct.unpack("<f", value)[0]
        if num == 1:
            x = v
        elif num == 2:
            y = v
        elif num == 3:
            z = v
        elif num == 4:
            w = v
    out = []
    for i, v in enumerate((w, -z, y, -x)):
        if v != 0:
            out.append(Proto.float32(i + 1, v))
    return Proto.serialize(out)


def _without_default_inputs(node):
    return Proto.serialize([(num, wt, value) for num, wt, value in Proto.parse(node)
                            if not (num == 17 and wt == 2)])


def _silence_default_inputs(collection):
    """Remove every defaultInputSlotData (field 17) from the legacy graph's nodes, keeping the links."""
    out = []
    for num, wt, value in Proto.parse(collection):
        if num == 1 and wt == 2:
            graph = []
            for gnum, gwt, gvalue in Proto.parse(value):
                if gnum in (3, 4) and gwt == 2:
                    graph.append((gnum, gwt, _without_default_inputs(gvalue)))
                else:
                    graph.append((gnum, gwt, gvalue))
            value = Proto.serialize(graph)
        out.append((num, wt, value))
    return Proto.serialize(out)


SAMPLER_ROTATION = Proto.serialize([
    Proto.float32(1, 90.0),                # DEPRECATED_rotation Euler x
    Proto.float32(2, 185.740356),          # Euler y
])
SAMPLER_TRANSFORM = Proto.serialize([
    Proto.bytes(1, b""),                   # position (0,0,0)
    Proto.bytes(2, SAMPLER_ROTATION),      # DEPRECATED_rotation (the old loader reads this, not a quaternion)
    Proto.float32(5, 1.0),                 # scale 1
])


def _round_hundredths(value):
    """Math.round(value * 100) / 100, as the app does (Python's round() is banker's rounding)."""
    n = value * 100.0
    return int(n + 0.5) / 100.0 if n >= 0 else -int(-n + 0.5) / 100.0


def build_chip(blob_name, seconds, audio_name):
    """Sample Audio chip: circuit_v2_data(8) -> root(2) -> node_datas(11) -> sample_audio_data(123)."""
    template = reference(base64.b64decode(CHIP_B64))

    def patch_node(node):
        node = _edit(node, 8, lambda tf: _edit(tf, 3, _counter_flip))       # transform_data.local_rotation

        def patch_sample(sample):
            out = []
            for num, wt, value in Proto.parse(sample):
                if num == 1:
                    out.append(Proto.bytes(1, utf8(blob_name)))
                elif num == 5:
                    out.append(Proto.float32(5, _round_hundredths(seconds)))
                elif num == 6:
                    out.append(Proto.bytes(6, utf8(audio_name)))
                else:
                    out.append((num, wt, value))
            return Proto.serialize(out)

        return _edit(node, 123, patch_sample)

    inv = _edit(template, 8, lambda cv2: _edit(cv2, 2, lambda root: _edit(root, 11, patch_node)))
    return replace_all(inv, bytes.fromhex(CHIP_NODE_ID), new_guid())       # fresh node id (appears twice)


def build_sampler(blob_name, channel=2, use_2d=False, random_circuit_ids=False):
    """Audio Sampler object: persistence_views(2) -> id(1) + transform(10) + sampler settings(29)."""
    template = reference(base64.b64decode(SAMPLER_B64))
    out = []
    for num, wt, value in Proto.parse(template):
        if num == 2 and wt == 2:
            view = []
            for vnum, vwt, vvalue in Proto.parse(value):
                if vnum == 1:
                    vvalue = new_guid()
                elif vnum == 10 and vwt == 2:
                    vvalue = SAMPLER_TRANSFORM
                elif vnum == 29:
                    settings = [Proto.bytes(1, utf8(blob_name))]
                    if use_2d:
                        settings.append(Proto.varint(3, 1))
                    if channel:
                        settings.append(Proto.varint(4, channel))
                    vvalue = Proto.serialize(settings)
                view.append((vnum, vwt, vvalue))
            value = Proto.serialize(view)
        elif num == 4 and wt == 2:                                         # legacy circuit_data
            value = _silence_default_inputs(value)                         # its play pin defaulted to 1
            if random_circuit_ids:
                for old in SAMPLER_CIRCUIT_IDS:
                    value = replace_all(value, bytes.fromhex(old), new_guid())
        out.append((num, wt, value))
    return Proto.serialize(out)


# ----------------------------------------------------------------------------------- the audio
class Opus:
    """libopus through ctypes: mono 24 kHz, 40 ms frames, 96 kbps, unconstrained VBR."""

    OPUS_APPLICATION_AUDIO = 2049
    OPUS_SET_BITRATE_REQUEST = 4002
    OPUS_SET_VBR_REQUEST = 4006
    OPUS_SET_COMPLEXITY_REQUEST = 4010
    OPUS_SET_VBR_CONSTRAINT_REQUEST = 4020

    def __init__(self, kbps):
        path = ctypes.util.find_library("opus")
        if not path:
            raise Fail("libopus was not found (install libopus0 / libopus)")
        self.lib = ctypes.CDLL(path)
        self.lib.opus_encoder_create.restype = ctypes.c_void_p
        self.lib.opus_encoder_create.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_int,
                                                 ctypes.POINTER(ctypes.c_int)]
        self.lib.opus_encoder_ctl.restype = ctypes.c_int
        self.lib.opus_encode.restype = ctypes.c_int
        self.lib.opus_encode.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_int16),
                                         ctypes.c_int, ctypes.c_char_p, ctypes.c_int]
        self.lib.opus_encoder_destroy.argtypes = [ctypes.c_void_p]
        err = ctypes.c_int(0)
        self.enc = self.lib.opus_encoder_create(RATE, 1, self.OPUS_APPLICATION_AUDIO, ctypes.byref(err))
        if err.value != 0 or not self.enc:
            raise Fail("could not start the Opus encoder (libopus error %d)" % err.value)
        self._ctl(self.OPUS_SET_BITRATE_REQUEST, kbps * 1000)
        self._ctl(self.OPUS_SET_VBR_REQUEST, 1)
        self._ctl(self.OPUS_SET_VBR_CONSTRAINT_REQUEST, 0)
        self._ctl(self.OPUS_SET_COMPLEXITY_REQUEST, COMPLEXITY)
        self.buf = ctypes.create_string_buffer(4000)
        self.packets = []

    def _ctl(self, request, value):
        if self.lib.opus_encoder_ctl(ctypes.c_void_p(self.enc), request, ctypes.c_int(value)) != 0:
            raise Fail("the Opus encoder refused a setting")

    def encode(self, frame):
        pcm = (ctypes.c_int16 * FRAME)(*frame)
        n = self.lib.opus_encode(ctypes.c_void_p(self.enc), pcm, FRAME, self.buf, len(self.buf))
        if n < 0:
            raise Fail("the Opus encoder failed (error %d)" % n)
        self.packets.append(self.buf.raw[:n])

    def close(self):
        if self.enc:
            self.lib.opus_encoder_destroy(self.enc)
            self.enc = None


def _ffmpeg():
    for cmd in ("ffmpeg", "ffmpeg.exe"):
        try:
            subprocess.run([cmd, "-version"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                           check=True)
            return cmd
        except (OSError, subprocess.CalledProcessError):
            continue
    raise Fail("ffmpeg was not found on PATH; it is needed to read the audio")


def encode_audio(path, kbps):
    """Decode with ffmpeg to 24 kHz mono PCM and encode it into 40 ms Opus packets."""
    ffmpeg = _ffmpeg()
    proc = subprocess.Popen(
        [ffmpeg, "-v", "error", "-nostdin", "-i", path, "-vn", "-ac", "1", "-ar", str(RATE),
         "-f", "s16le", "-"],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    enc = Opus(kbps)
    fill = bytearray()
    try:
        while True:
            chunk = proc.stdout.read(FRAME * 2)
            if not chunk:
                break
            fill += chunk
            while len(fill) >= FRAME * 2:
                enc.encode(struct.unpack("<%dh" % FRAME, bytes(fill[:FRAME * 2])))
                del fill[:FRAME * 2]
        err = proc.stderr.read().decode("utf-8", "replace")
        code = proc.wait()
        if not enc.packets:
            raise Fail("could not read the audio with ffmpeg: " + (err.strip()[:300] or "no audio"))
        if fill:
            samples = struct.unpack("<%dh" % (len(fill) // 2), bytes(fill))
            enc.encode(list(samples) + [0] * (FRAME - len(samples)))
    finally:
        enc.close()
        if proc.poll() is None:
            proc.kill()
    return enc.packets


def cover_from(path):
    """The picture embedded in the file (cover art), or a thumbnail beside it, as JPEG bytes.

    yt-dlp writes a download's thumbnail as a sibling with the same stem; ffmpeg writes the
    embedded cover of a song as a JPEG.
    """
    try:
        proc = subprocess.run(
            [_ffmpeg(), "-v", "error", "-nostdin", "-i", path, "-map", "0:v:0", "-frames:v", "1",
             "-c:v", "mjpeg", "-f", "image2pipe", "-"],
            stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=120)
    except (OSError, subprocess.SubprocessError):
        proc = None
    if proc is not None and proc.returncode == 0 and proc.stdout[:2] == b"\xff\xd8":
        return proc.stdout
    stem = os.path.splitext(path)[0]
    for ext in (".jpg", ".jpeg", ".png", ".webp"):
        beside = stem + ext
        if os.path.isfile(beside):
            try:
                with open(beside, "rb") as f:
                    data = f.read(MAX_PICTURE)
            except OSError:
                continue
            if data[:2] == b"\xff\xd8":
                return data
            try:
                return to_jpeg(data, os.path.basename(beside))
            except Fail:
                continue
    return None


def is_url(text):
    """A web link (something yt-dlp can be pointed at) rather than a path."""
    try:
        parts = urllib.parse.urlsplit((text or "").strip())
    except ValueError:
        return False
    return parts.scheme in ("http", "https") and bool(parts.netloc)


def _ytdlp():
    """The command that runs yt-dlp: the program on PATH, else the Python module."""
    for name in ("yt-dlp", "yt-dlp.exe", "youtube-dl", "youtube-dl.exe"):
        if shutil.which(name):
            return [name]
    try:
        import yt_dlp  # noqa: F401
    except ImportError:
        raise Fail("yt-dlp was not found; install it (pip install yt-dlp), or use a local audio file")
    return [sys.executable, "-m", "yt_dlp"]


def download_audio(url, folder, log=lambda line: None):
    """Download a link's audio with yt-dlp into folder and return the file it wrote."""
    url = (url or "").strip()
    if not is_url(url):
        raise Fail("not a link: %s" % url)
    try:
        os.makedirs(folder, exist_ok=True)
    except OSError as e:
        raise Fail("could not make %s: %s" % (folder, e.strerror or e))
    attempts = [
        [],
        ["--extractor-args", "youtube:player_client=web_embedded,android_vr"],
    ]
    last_err = ""
    bot = False
    for n, extra in enumerate(attempts):
        if n:
            log("YouTube asked for a sign-in; trying another player ...")
        cmd = _ytdlp() + [
            "--no-playlist", "--no-simulate", "--newline", "--no-warnings",
            "-f", "bestaudio/best",
            "--write-thumbnail", "--convert-thumbnails", "jpg",
            *extra,
            "-o", os.path.join(folder, "%(title).150B [%(id)s].%(ext)s"),
            "--print", "after_move:filepath",
            url,
        ]
        log("downloading %s ..." % url)
        try:
            proc = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=3600)
        except subprocess.TimeoutExpired:
            raise Fail("the download took longer than an hour and was stopped")
        except OSError as e:
            raise Fail("could not run yt-dlp: %s" % (e.strerror or e))
        out = proc.stdout.decode("utf-8", "replace")
        err_raw = proc.stderr.decode("utf-8", "replace")
        lines = [line.strip() for line in out.splitlines() if line.strip()]
        wanted = [line for line in lines if line.lower().endswith(VIDEO_EXTS)]
        path = os.path.basename(wanted[-1]) if wanted else (os.path.basename(lines[-1]) if lines else "")
        path = os.path.join(folder, path) if path else ""
        if path and os.path.isfile(path):
            return path
        err = err_raw.strip().splitlines()
        last_err = err[-1][:300] if err else ("exit code %d" % proc.returncode if proc.returncode else "")
        low = (out + "\n" + err_raw).lower()
        if any(s in low for s in ("not a bot", "sign in to confirm", "use --cookies")):
            bot = True
            if n == 0:
                continue
            break
        if proc.returncode != 0:
            break
        # The --print line went missing (an old yt-dlp): take the newest file in the folder.
        try:
            names = [os.path.join(folder, nm) for nm in os.listdir(folder) if nm.lower().endswith(VIDEO_EXTS)]
        except OSError:
            names = []
        if names:
            path = max(names, key=os.path.getmtime)
            log("  saved %s" % os.path.basename(path))
            return path
        break
    if bot:
        raise Fail("YouTube blocked the download with a bot check. Try again in a moment, or upload the audio file from your device.")
    if last_err:
        raise Fail("yt-dlp could not download it: " + last_err)
    raise Fail("yt-dlp finished but wrote no audio file")


VIDEO_EXTS = (".mp3", ".m4a", ".opus", ".ogg", ".oga", ".webm", ".aac", ".flac", ".wav", ".aiff",
              ".aif", ".mp4", ".mkv", ".wma")


def to_jpeg(data, label="the picture"):
    """A picture the server takes: already a JPEG, or converted/shrunk with Pillow."""
    if data[:2] == b"\xff\xd8":
        return data
    try:
        from PIL import Image
    except ImportError:
        raise Fail("%s is not a JPEG, and Pillow is needed to convert it (pip install pillow)" % label)
    try:
        im = Image.open(io.BytesIO(data))
        im.load()
    except Exception:
        raise Fail("%s is not a picture I can read" % label)
    if im.mode not in ("RGB", "L"):
        im = im.convert("RGB")
    longest = max(im.size)
    if longest > 1024:
        scale = 1024.0 / longest
        im = im.resize((max(1, round(im.width * scale)), max(1, round(im.height * scale))),
                       Image.LANCZOS)
    out = io.BytesIO()
    im.convert("RGB").save(out, "JPEG", quality=88)
    return out.getvalue()


# ----------------------------------------------------------------------------------- the names
class Names:
    LIMIT_MSG = re.compile(
        r"(?:at most|no more than|up to|maximum of|maximum|max(?:imum)?\.?)\s+(\d{1,3})\s*(?:characters|chars|letters)"
        r"|(\d{1,3})\s*(?:characters|chars)\s*(?:or fewer|or less|max(?:imum)?)",
        re.IGNORECASE)

    @staticmethod
    def is_recflare(*urls):
        for url in urls:
            if not url:
                continue
            try:
                host = urllib.parse.urlsplit(url if "://" in url else "https://" + url).hostname or ""
            except ValueError:
                continue
            host = host.lower().rstrip(".")
            if host == RECFLARE_DOMAIN or host.endswith("." + RECFLARE_DOMAIN):
                return True
        return False

    @staticmethod
    def name_limit(*urls):
        return RECFLARE_NAME_MAX if Names.is_recflare(*urls) else 0

    @staticmethod
    def clean_name(text, limit=0):
        text = re.sub(r"[^A-Za-z0-9 :\-]+", " ", text or "")
        text = re.sub(r"\s+", " ", text).strip()
        if len(text) < 3:
            text = (text + " audio").strip()
        if limit > 0 and len(text) > limit:
            text = text[:limit].strip()
        return text

    @staticmethod
    def max_limit_from(message):
        m = Names.LIMIT_MSG.search(message or "")
        if not m:
            return 0
        return int(m.group(1) or m.group(2))

    @staticmethod
    def stem(path):
        stem = os.path.splitext(os.path.basename(path))[0]
        return stem.strip() or "audio"

    @staticmethod
    def jwt_claim(token, name):
        try:
            part = token.strip().split(".")[1]
            part += "=" * (-len(part) % 4)
            claims = json.loads(base64.urlsafe_b64decode(part))
            value = claims.get(name)
            return str(value) if value not in (None, "") else None
        except Exception:
            return None

    @staticmethod
    def jwt_account_id(token):
        for key in ("sub", "nameid", "accountId", "AccountId", "playerId", "PlayerId", "id",
                    "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/nameidentifier"):
            value = Names.jwt_claim(token, key)
            if value is None:
                continue
            try:
                n = int(str(value).strip())
                if 0 < n < (1 << 31):
                    return n
            except ValueError:
                pass
        return 0


# --------------------------------------------------------------------------------- the server
def base_url(text):
    s = (text or "").strip()
    while s.endswith("/"):
        s = s[:-1]
    return s


def ns_urls(text):
    t = (text or "").strip()
    if not t:
        raise Fail("empty name server address")
    prefixes = [""] if "://" in t else ["https://", "http://"]
    out = []
    for prefix in prefixes:
        u = urllib.parse.urlsplit(prefix + t)
        if not u.hostname:
            raise Fail("not a valid name server address: '%s'" % text)
        path = u.path or "/"
        if u.query:
            path += "?" + u.query
        out.append("%s://%s%s" % (u.scheme, u.netloc, path))
    return out


class Nameserver:
    def __init__(self, url, endpoints):
        self.url = url
        self.endpoints = endpoints

    def get(self, label):
        for key, value in self.endpoints.items():
            if key.lower() == label.lower():
                return value
        return None

    def labels(self):
        return ", ".join(sorted(self.endpoints))


class Answer:
    __slots__ = ("code", "reason", "body")

    def __init__(self, code, reason, body):
        self.code, self.reason, self.body = code, reason, body


class Server:
    """Name server, auth, storage and API. Every request carries the game's user agent."""

    def __init__(self, user_agent=USER_AGENT):
        self.ua = user_agent or USER_AGENT
        self.token = ""
        self.signing_key = ""
        self.images_host = ""
        self.cdn_host = ""
        self.device_id = os.urandom(16).hex()
        self.platform = "1"
        self.platform_id = "0"
        self.omit_version = False
        self.client_fields = False
        self.build_key = False

    # ---------------------------------------------------------------- plumbing
    def _request(self, method, url, body=None, ctype=None, bearer=False, timeout=120):
        request = urllib.request.Request(url, data=body, method=method)
        request.add_header("User-Agent", self.ua)
        request.add_header("Accept", "application/json")
        if bearer:
            request.add_header("Authorization", "Bearer " + self.token)
            if self.signing_key:
                path = urllib.parse.urlsplit(url).path or "/"
                request.add_header("X-RNSIG", self.signature(path, body))
        if body is not None and ctype:
            request.add_header("Content-Type", ctype)
        try:
            with urllib.request.urlopen(request, timeout=timeout) as answer:
                return Answer(answer.status, answer.reason, answer.read().decode("utf-8", "replace"))
        except urllib.error.HTTPError as e:
            try:
                text = e.read().decode("utf-8", "replace")
            except Exception:
                text = ""
            return Answer(e.code, e.reason, text)
        except (urllib.error.URLError, OSError) as e:
            raise Fail("%s %s failed: %s" % (method, url, getattr(e, "reason", e)), network=True)

    def _http(self, method, url, body=None, ctype=None, bearer=False, timeout=120):
        answer = self._request(method, url, body, ctype, bearer, timeout)
        if answer.code >= 400:
            raise Fail("%s %s -> HTTP %d %s\n%s"
                       % (method, url, answer.code, answer.reason, answer.body[:500]))
        return answer.body

    def _json(self, method, url, body=None, ctype="application/json"):
        text = self._http(method, url, body, ctype, True, 120)
        try:
            return json.loads(text)
        except ValueError:
            raise Fail("%s %s returned non-JSON: %s" % (method, url, text[:300]))

    def signature(self, uri, body):
        key = base64.b64decode(self.signing_key + "=" * (-len(self.signing_key) % 4))
        if not key:
            raise Fail("the login key is not valid base64")
        mac = hmac.new(key, digestmod=hashlib.sha256)
        mac.update(uri.encode("ascii", "replace"))
        if body:
            n = len(body)
            mac.update(struct.pack("<I", n))
            if n > 2048:
                section = n // 16
                for i in range(16):
                    mac.update(body[i * section:i * section + 128])
            else:
                mac.update(body)
        return base64.b64encode(mac.digest()).decode("ascii")

    # ------------------------------------------------------------ name server
    def discover(self, ns):
        last = "no address to try"
        for url in ns_urls(ns):
            try:
                text = self._http("GET", url, None, None, False, 20)
            except Fail as f:
                if f.network:
                    last = "could not reach the name server %s: %s" % (url, f)
                    continue
                raise Fail("name server %s" % f)
            try:
                doc = json.loads(text)
            except ValueError:
                raise Fail("name server %s did not return JSON: %s" % (url, text[:200]))
            endpoints = {}
            note = ""
            if isinstance(doc, dict):
                for key, value in doc.items():
                    if not isinstance(value, str):
                        continue
                    if re.match(r"(?i)^https?://.*", value):
                        endpoints[key] = base_url(value)
                    elif not note:
                        note = value
            if not endpoints:
                raise Fail("name server %s lists no services" % url + (": %s" % note[:200] if note else ""))
            return Nameserver(url, endpoints)
        raise Fail(last)

    # ------------------------------------------------------------------- auth
    def login(self, auth_base, username, password, code="", emailed=False, login_context=""):
        url = base_url(auth_base) + "/connect/token"
        sent_code = bool(code)
        while True:
            form = [("grant_type", "password"), ("username", username), ("password", password)]
            if self.platform != "0" or self.platform_id != "0":
                form += [("platform", self.platform), ("platform_id", self.platform_id)]
            if not self.omit_version:
                form.append(("ver", CLIENT_VERSION))
            form.append(("device_id", self.device_id))
            if login_context:
                form.append(("login_context", login_context))
            if sent_code:
                form.append(("security_code" if emailed else "2fa_code", code))
            if self.client_fields:
                form += [("client_id", "recroom"), ("client_secret", "recroom"),
                         ("platform", "0"), ("platform_id", "0"),
                         ("platform_auth", '{"Ticket":"x","AppId":0}')]
            if self.build_key:
                form.append(("build_key", BUILD_KEY))
            body = urllib.parse.urlencode(form).encode("utf-8")
            try:
                answer = self._request("POST", url, body, "application/x-www-form-urlencoded", False, 30)
            except Fail as f:
                raise Fail("login at %s failed: %s"
                           % (url, re.sub(r"^POST \S+ failed: ", "", str(f))), network=True)

            try:
                doc = json.loads(answer.body)
            except ValueError:
                doc = None
            err = doc.get("error", "") if isinstance(doc, dict) else ""
            why = doc.get("error_description", "") if isinstance(doc, dict) else ""
            low = (why + " " + (answer.body or "")).lower()
            if err == "continue_2fa":
                raise Fail(why or "enter the code from your authenticator app",
                           two_factor=Fail.TOTP_REQUIRED)
            if err == "security_code required":
                raise Fail(why or "enter the security code emailed to you",
                           two_factor=Fail.EMAIL_REQUIRED, emailed=True)
            if err in ("invalid 2fa_code", "invalid security_code"):
                raise Fail(why or "the code was not accepted",
                           two_factor=Fail.CODE_WRONG, emailed=(err == "invalid security_code"))
            if ("game version is not supported" in low or "update your game" in low
                    or "version of the game is no longer supported" in low or "update the game" in low) and not self.omit_version:
                self.omit_version = True
                continue
            if ("build_key" in low or "buildkey field is required" in low) and not self.build_key:
                self.build_key = True
                continue
            if ("platform verification failed" in low or "unsupported_platform_type" in low) and not self.client_fields:
                self.client_fields = True
                continue
            if (answer.code in (400, 401, 422) and not self.client_fields
                    and err in ("invalid_request", "invalid_client", "unsupported_platform_type")):
                self.client_fields = True
                continue
            if answer.code >= 400:
                if sent_code and not answer.body.strip():
                    raise Fail("the code was not accepted", two_factor=Fail.CODE_WRONG, emailed=emailed)
                raise Fail("login at %s -> HTTP %d %s\n%s"
                           % (url, answer.code, answer.reason, answer.body[:500]))
            token = doc.get("access_token") if isinstance(doc, dict) else None
            if not isinstance(token, str) or not token:
                raise Fail("login at %s gave no access_token: %s" % (url, answer.body[:200]))
            self.signing_key = str((doc or {}).get("key") or "").strip()
            return token, self.signing_key

    # ---------------------------------------------------------------- inventions
    def upload(self, storage_base, file_type, filename, blob, field, ctype):
        boundary = "----inventor" + os.urandom(10).hex()
        safe = (filename or "").replace('"', "'")
        head = (
            '--%s\r\nContent-Disposition: form-data; name="FileType"\r\n\r\n%d\r\n'
            '--%s\r\nContent-Disposition: form-data; name="%s"; filename="%s"\r\nContent-Type: %s\r\n\r\n'
            % (boundary, file_type, boundary, field, safe, ctype)
        ).encode("utf-8")
        body = head + blob + ("\r\n--%s--\r\n" % boundary).encode("utf-8")
        answer = self._json("POST", base_url(storage_base) + "/upload", body,
                            "multipart/form-data; boundary=" + boundary)
        name = answer.get("filename") if isinstance(answer, dict) else None
        if not isinstance(name, str) or not name:
            raise Fail("upload gave no filename: %s" % json.dumps(answer)[:300])
        return name

    def upload_saved_image(self, api_base, jpg):
        boundary = "----inventor" + os.urandom(10).hex()
        meta = json.dumps({"playerIds": None, "savedImageType": SAVED_IMAGE_INVENTION,
                           "roomId": 0, "playerEventId": 0, "accessibility": 0, "description": None})
        body = (
            '--%s\r\nContent-Disposition: form-data; name="imgMeta"\r\n'
            'Content-Type: text/plain; charset=utf-8\r\n\r\n%s\r\n'
            '--%s\r\nContent-Disposition: form-data; name="image"; filename="file.bin"\r\n'
            'Content-Type: image/jpeg\r\n\r\n' % (boundary, meta, boundary)
        ).encode("utf-8") + jpg + ("\r\n--%s--\r\n" % boundary).encode("utf-8")
        answer = self._json("POST", base_url(api_base) + "/api/images/v4/uploadsaved", body,
                            "multipart/form-data; boundary=" + boundary)
        name = answer.get("imageName") if isinstance(answer, dict) else None
        if not isinstance(name, str) or not name:
            raise Fail("the image service gave no imageName: %s" % json.dumps(answer)[:300])
        return name

    def set_image(self, api_base, invention_id, image_name):
        payload = {"InventionId": invention_id, "Name": None, "Description": None,
                   "LongDescription": None, "ImageName": image_name, "TagsRequest": None}
        answer = self._json("PUT", base_url(api_base) + "/api/inventions/v2/metadata",
                            json.dumps(payload).encode("utf-8"))
        if _find(answer, "success") is False:
            raise Fail("setting the image refused: %s" % _describe(answer))

    def save(self, api_base, version, payload):
        answer = self._json("POST", base_url(api_base) + "/api/inventions/v%d/save" % version,
                            json.dumps(payload).encode("utf-8"))
        if _find(answer, "success") is False:
            raise Fail("save refused: %s" % _describe(answer))
        error = _find(answer, "error")
        invention_id = _find(answer, "inventionid")
        if error not in (None, False, "") and invention_id is None:
            raise Fail("save refused: %s" % error)
        return invention_id

    def publish(self, api_base, invention_id, permission, accessibility, price):
        payload = {"InventionId": invention_id, "Permission": permission,
                   "Accessibility": accessibility, "Price": price if price > 0 else None}
        answer = self._json("POST", base_url(api_base) + "/api/inventions/v4/publish",
                            json.dumps(payload).encode("utf-8"))
        status = _find(answer, "Status")
        if isinstance(status, (int, float)) and int(status) != 0:
            raise Fail("publish refused: %s" % _describe(answer))
        error = _find(answer, "error")
        if error not in (None, False, "") and _find(answer, "InventionId") is None:
            raise Fail("publish refused: %s" % error)
        if _find(answer, "ForceCannotPublish") is True:
            raise Fail("the server will not publish this invention (ForceCannotPublish)")
        access = _find(answer, "Accessibility")
        return not (isinstance(access, (int, float)) and int(access) == 0)

    def htr_on_cdn(self, blob_name):
        """The name the uploaded .htr really has on the CDN: the name without or with ".htr", whichever a GET
        answers 200. Empty when neither is there yet (or when the name server gives no CDN)."""
        if not blob_name or not self.cdn_host:
            return ""
        bare = blob_name[:-4] if blob_name.lower().endswith(".htr") else blob_name
        for _ in range(3):
            for name in (bare, bare + ".htr"):
                for prefix in ("data/", ""):
                    try:
                        answer = self._request("GET", base_url(self.cdn_host) + "/" + prefix + name.replace(" ", "%20"),
                                               None, None, False, 15)
                        if answer.code == 200:
                            return name
                    except Fail:
                        pass
            time.sleep(0.7)
        return ""

    def image_on_host(self, image_name):
        if not image_name:
            return ""
        for _ in range(3):
            for host in (self.images_host, self.cdn_host):
                if not host:
                    continue
                try:
                    answer = self._request("GET", base_url(host) + "/" + image_name.replace(" ", "%20"),
                                           None, "image/*", False, 15)
                    if answer.code == 200:
                        return "the image host" if host == self.images_host else "the CDN"
                except Fail:
                    pass
            time.sleep(0.7)
        return ""


def _find(obj, key):
    """First member by name, any case, anywhere in the document (the API nests its answers)."""
    if isinstance(obj, dict):
        for k, v in obj.items():
            if isinstance(k, str) and k.lower() == key.lower():
                return v
        for v in obj.values():
            found = _find(v, key)
            if found is not None:
                return found
    elif isinstance(obj, list):
        for v in obj:
            found = _find(v, key)
            if found is not None:
                return found
    return None


def _truthy(value):
    return value is not None and value is not False and value != ""


def _describe(answer):
    error = _find(answer, "error")
    return str(error) if _truthy(error) else json.dumps(answer)[:300]


class Session:
    """Name server lookup + login, done once per run."""

    def __init__(self, server, api, storage, token):
        self.server = server
        self.api = api
        self.storage = storage
        self.token = token
        self.name_limit = 0

    @staticmethod
    def open(ns, username, password, token, two_factor, log, user_agent=USER_AGENT,
             device_id=None, platform_id=None):
        server = Server(user_agent)
        if device_id:
            server.device_id = device_id.strip()
        if (ns or "").startswith("direct="):
            # RecFlare site integration: skip name server discovery and use the local server.
            base = base_url(ns[len("direct="):])
            api, storage, auth = base + "/api", base + "/storage", base + "/auth"
            log("direct server %s" % base)
            class _Direct:
                url = base
                def labels(self):
                    return "direct"
            ns_info = _Direct()
        else:
            ns_info = server.discover(ns)
            api, storage, auth = ns_info.get("API"), ns_info.get("Storage"), ns_info.get("Auth")
            server.images_host = (ns_info.get("Images") or "").strip()
            server.cdn_host = (ns_info.get("CDN") or "").strip()
        if api is None:
            raise Fail("the name server %s has no API address (it lists: %s)"
                       % (ns_info.url, ns_info.labels()))
        log("name server %s: API %s | Storage %s | Auth %s"
            % (ns_info.url, api, storage or (api + " (same as the API)"), auth or "-"))
        token = (token or "").strip()
        signing_key = ""
        if username and password:
            try:
                if auth is None:
                    raise Fail("the name server %s has no Auth address (it lists: %s)"
                               % (ns_info.url, ns_info.labels()))
                if platform_id:
                    server.platform_id = platform_id.strip()
                elif token:
                    server.platform = Names.jwt_claim(token, "rn.plat") or server.platform
                    server.platform_id = Names.jwt_claim(token, "rn.platid") or server.platform_id
                token, signing_key = _login_with_second_factor(server, auth, username, password,
                                                               two_factor, log)
                log("logged in as %s." % username)
                if not signing_key:
                    log("warning: the login gave no signing key, so requests will not get X-RNSIG.")
            except Fail as f:
                if not token:
                    raise
                log("warning: password login did not work, using the bearer token instead: %s" % f)
        elif not token:
            raise Fail("give a username and password, or a bearer token")
        if not signing_key and token:
            signing_key = Names.jwt_claim(token, "vanadium.key") or ""
            if signing_key:
                log("using the signing key from the bearer token.")
        server.token = token
        server.signing_key = signing_key
        return Session(server, api, storage or api, token)


def _login_with_second_factor(server, auth, username, password, code, log):
    context = os.urandom(8).hex()
    code = (code or "").strip()
    emailed = False
    wrong = 0
    while True:
        try:
            return server.login(auth, username, password, code, emailed, context)
        except Fail as f:
            if f.two_factor == Fail.NO_2FA:
                raise
            if f.two_factor == Fail.CODE_WRONG:
                emailed = f.emailed or emailed
                wrong += 1
                if wrong >= 3:
                    raise Fail("the two-factor code was not accepted 3 times, so the login was stopped")
                log("the code was not accepted.")
                ask = "That code was not accepted. Enter the newest code%s." % (
                    " from your email" if emailed else " from your authenticator app")
            else:
                emailed = f.two_factor == Fail.EMAIL_REQUIRED
                log("the server wants a %s." % (
                    "security code (emailed to you)" if emailed
                    else "two-factor code (authenticator app)"))
                ask = (str(f)[:1].upper() + str(f)[1:] + ".") if str(f) else "Enter your code."
            try:
                typed = (ASK_TWO_FACTOR(ask) if ASK_TWO_FACTOR else input(ask + " ")) or ""
                typed = typed.strip()
            except (EOFError, KeyboardInterrupt):
                typed = ""
            if not typed:
                raise Fail("no two-factor code was entered, so the login was cancelled")
            code = typed


# ------------------------------------------------------------------------------- the pipeline
def run_file(path, options, session, log):
    stem = Names.stem(path)
    typed = (options.name or "").strip() or None
    limit = Names.name_limit(session.api if session else None, session.storage if session else None)
    if session and session.name_limit:
        limit = min(limit, session.name_limit) if limit else session.name_limit
    name = Names.clean_name(typed or stem, limit)
    if typed and name != typed:
        log("note: name sanitized to '%s'" % name)
    creator = Names.jwt_account_id(session.token) if session else 0

    log("encoding %s -> Opus 24 kHz mono, 40 ms packets, %d kbps ..." % (stem, options.bitrate))
    packets = encode_audio(path, options.bitrate)
    if not packets:
        raise Fail("no audio packets produced")
    odd = sum(1 for p in packets if packet_samples_48k(p) != 1920)
    if odd:
        log("warning: %d packets are not 40 ms long" % odd)
    htr = Htr.build(packets, creator, options.bitrate)
    htr.check(packets)
    log("  %d packets, %.2f s, %d bytes, creator_id=%s"
        % (len(packets), htr.seconds, len(htr.data), creator or "-"))

    cover = None
    if options.image:
        cover = options.image_data
        log("  chosen image ready (%d bytes)" % len(cover))
    elif not options.no_cover:
        cover = cover_from(path)
        log("  cover art ready (%d bytes)" % len(cover)) if cover else log("  no embedded cover art in this file")

    result = {"htr": htr, "name": name, "blob": None, "invention_id": None,
              "image": None, "published": False}

    if session:
        log("uploading .htr (FileType %d) ..." % FILETYPE_HTR)
        blob = session.server.upload(session.storage, FILETYPE_HTR, stem + ".htr",
                                     htr.data, "file", "application/octet-stream")
    else:
        blob = time.strftime("%Y-%m-%d") + "/" + str(uuid.uuid4()) + ".htr"
    log("  blob_name: %s" % blob)

    on_cdn = session.server.htr_on_cdn(blob) if session else ""
    if on_cdn:
        if on_cdn != blob:
            log("  the .htr is on the CDN as %s" % on_cdn)
        blob = on_cdn
    elif session and session.server.cdn_host:
        log("warning: could not find the .htr on the CDN yet: %s" % blob)
    result["blob"] = blob

    if options.kind == "chip":
        chip_blob = blob if on_cdn or blob.endswith(".htr") else blob + ".htr"
        audio_name = (options.audio_name or "").strip() or stem
        if len(audio_name) > 64:
            audio_name = audio_name[:64]
        inv = build_chip(chip_blob, htr.seconds, audio_name)
        log("  Sample Audio chip: blobName=%s, %.2f s, audio_name='%s'"
            % (chip_blob, htr.seconds, audio_name))
    else:
        inv = build_sampler(blob, options.channel, options.use_2d, options.random_circuit_ids)
        log("  Audio Sampler object: blob_name=%s, channel %d" % (blob, options.channel))
    result["inv"] = inv
    log("built %s.htr (%d bytes) and %s.inv (%d bytes)" % (stem, len(htr.data), stem, len(inv)))

    if not session:
        out = options.out
        os.makedirs(out, exist_ok=True)
        with open(os.path.join(out, stem + ".htr"), "wb") as f:
            f.write(htr.data)
        with open(os.path.join(out, stem + ".inv"), "wb") as f:
            f.write(inv)
        if cover:
            with open(os.path.join(out, stem + ".jpg"), "wb") as f:
                f.write(cover)
        log("no name server given: nothing uploaded. Files kept in %s" % out)
        return result

    image_name = ""
    if cover:
        log("uploading cover image (FileType %d) ..." % FILETYPE_IMAGE)
        try:
            image_name = session.server.upload(session.storage, FILETYPE_IMAGE, stem + ".jpg",
                                               cover, "File", "image/jpeg")
            log("  image_name: %s" % image_name)
        except Fail as f:
            log("  the storage upload did not take it: %s" % f)
            try:
                image_name = session.server.upload_saved_image(session.api, cover)
                log("  image_name: %s" % image_name)
            except Fail as f2:
                log("warning: cover upload failed, continuing without an image: %s" % f2)
        if image_name and not session.server.image_on_host(image_name):
            log("  that image does not load from the image host, so the image service is used instead ...")
            try:
                image_name = session.server.upload_saved_image(session.api, cover)
                log("  image_name: %s" % image_name)
            except Fail as f:
                log("warning: the image service did not take it either: %s" % f)
    if not image_name and Names.is_recflare(session.api, session.storage):
        image_name = DEFAULT_IMAGE_NAME
        log("no image given or found: using the default RecFlare image")
    result["image"] = image_name or None

    log("uploading .inv (FileType %d) ..." % FILETYPE_INV)
    inv_name = session.server.upload(session.storage, FILETYPE_INV, stem + ".inv", inv,
                                     "file", "application/octet-stream")
    payload = {
        "name": name, "description": options.description, "imageName": image_name,
        "instantiationCost": 0, "lightsCost": 0, "chipsCost": 0, "cloudVariablesCost": 0,
        "aiCost": 0, "inkCost": 1, "referencedInventions": [],
        "inventionDataFilename": inv_name,
    }
    version = options.save_version
    log("saving invention '%s' (v%d) ..." % (name, version))
    invention_id = None
    shorter_attempts = 0
    while True:
        try:
            invention_id = session.server.save(session.api, version, payload)
            break
        except Fail as f:
            if version >= 9 and "HTTP 404" in str(f):
                version = 7 if version >= 9 else 6
                log("the server has no v%d/save, so v%d is tried." % (options.save_version, version))
                continue
            limit_from_message = Names.max_limit_from(str(f))
            shorter = Names.clean_name(name, limit_from_message) if limit_from_message >= 3 else name
            if shorter_attempts >= 2 or limit_from_message < 3 or shorter == name:
                raise
            shorter_attempts += 1
            log("the server allows names up to %d characters: shortening the name to '%s' and trying again"
                % (limit_from_message, shorter))
            name = shorter
            payload["name"] = name
            session.name_limit = limit_from_message
    result["invention_id"] = invention_id
    log("saved. InventionId=%s  inventionDataFilename=%s" % (invention_id, inv_name))

    if image_name and invention_id is not None:
        try:
            session.server.set_image(session.api, invention_id, image_name)
            log("invention image set.")
        except Fail as f:
            log("warning: could not set the invention image: %s" % f)
    if image_name:
        where = session.server.image_on_host(image_name)
        if where:
            log("the image loads from %s: %s" % (where, image_name))
        else:
            log("warning: the image does not load from the image host or the CDN yet: %s" % image_name)

    if options.publish:
        if invention_id is None:
            raise Fail("saved, but the server returned no InventionId, so it can't be published")
        log("publishing %s (permission %d, %s, price %d) ..."
            % (invention_id, options.permission,
               "Unlisted" if options.accessibility == 2 else "Public", options.price))
        result["published"] = session.server.publish(session.api, invention_id, options.permission,
                                                     options.accessibility, options.price)
        log("published." if result["published"] else
            "warning: the server answered, but the invention is not marked published")
    return result


# ---------------------------------------------------------------------------------------- CLI
class Options:
    def __init__(self):
        self.kind = "chip"
        self.name = None
        self.description = DEFAULT_DESCRIPTION
        self.audio_name = None
        self.channel = 2
        self.use_2d = False
        self.random_circuit_ids = False
        self.bitrate = 96
        self.image = None
        self.image_data = None
        self.no_cover = False
        self.out = "out"
        self.publish = False
        self.permission = 20
        self.accessibility = 1
        self.price = 0
        self.save_version = SAVE_VERSION
        self.delay = 10


def parser():
    p = argparse.ArgumentParser(
        prog=NAME,
        description="Turn an audio file into a Rec Room invention (.htr + .inv) and upload it.")
    p.add_argument("files", nargs="+", metavar="FILE",
                   help="audio files (anything ffmpeg reads), or links yt-dlp can download")
    p.add_argument("--ns", default="", help="name server; without it the files are built but not uploaded")
    p.add_argument("-u", "--username", default="", help="account name")
    p.add_argument("-p", "--password", default="", help="password (asked for when left out)")
    p.add_argument("--token", default="", help="bearer token instead of a password")
    p.add_argument("--2fa", dest="two_factor", default="", metavar="CODE",
                   help="two-factor code, if the account has one (asked for otherwise)")
    p.add_argument("-n", "--name", default=None, help="invention name (default: the file's name)")
    p.add_argument("-d", "--description", default=DEFAULT_DESCRIPTION,
                   help='description (default: "%(default)s"; pass "" for none)')
    p.add_argument("-k", "--kind", default="chip", choices=["chip", "sampler"],
                   help="chip = Sample Audio chip, sampler = Audio Sampler object (default: %(default)s)")
    p.add_argument("--audio-name", default=None, help="chip audio_name (default: the file's name)")
    p.add_argument("--channel", type=int, default=2, help="sampler channel (default: %(default)s)")
    p.add_argument("--2d", dest="use_2d", action="store_true", help="sampler: play as 2D audio")
    p.add_argument("--random-circuit-ids", action="store_true",
                   help="sampler: give its legacy circuit nodes fresh ids")
    p.add_argument("--bitrate", type=int, default=96, help="Opus bitrate in kbps (default: %(default)s)")
    p.add_argument("-i", "--image", default=None, help="picture to give the invention (JPEG, or Pillow reads it)")
    p.add_argument("--no-cover", action="store_true", help="do not take the picture embedded in the audio")
    p.add_argument("--out", default="out",
                   help="where files go when nothing is uploaded, and downloads (default: %(default)s)")
    p.add_argument("--publish", action="store_true", help="publish the invention after saving it")
    p.add_argument("--permission", type=int, default=20, choices=[20, 40, 60, 80, 100],
                   help="20 UseOnly, 40 EditAndSave, 60 Publish, 80 Charge, 100 Unlimited (default: %(default)s)")
    p.add_argument("--accessibility", default="public", choices=["public", "unlisted"],
                   help="who can find it (default: %(default)s)")
    p.add_argument("--price", type=int, default=0, help="price when permission is 80 (default: %(default)s)")
    p.add_argument("--save-version", type=int, default=SAVE_VERSION, choices=[9, 7, 6],
                   help="save API version (default: %(default)s)")
    p.add_argument("--delay", type=int, default=10, metavar="SECONDS",
                   help="seconds between one file and the next (default: %(default)s; 0 = no wait)")
    p.add_argument("--user-agent", default=USER_AGENT, help="sent on every request (default: %(default)s)")
    p.add_argument("--version", action="version", version="%s %s" % (NAME, VERSION))
    return p


def main(argv=None):
    args = parser().parse_args(argv)
    log = lambda line: print(line, flush=True)

    paths = []
    for item in args.files:
        if is_url(item):
            try:
                paths.append(download_audio(item, os.path.join(args.out, "audio"), log))
            except Fail as f:
                print("%s: %s: %s" % (NAME, item, f), file=sys.stderr)
                return 1
        elif os.path.isfile(item):
            paths.append(item)
        else:
            print("%s: no such file: %s" % (NAME, item), file=sys.stderr)
            return 2
    if args.ns and not args.token:
        if not args.username:
            print("%s: give --username and a password, or --token" % NAME, file=sys.stderr)
            return 2
        if not args.password:
            try:
                args.password = getpass.getpass("Password for %s: " % args.username)
            except (EOFError, KeyboardInterrupt):
                print("\n%s: no password entered" % NAME, file=sys.stderr)
                return 2
    if args.bitrate < 8 or args.bitrate > 256:
        print("%s: --bitrate must be between 8 and 256 kbps" % NAME, file=sys.stderr)
        return 2
    if args.delay < 0 or args.delay > 3600:
        print("%s: --delay must be between 0 and 3600 seconds" % NAME, file=sys.stderr)
        return 2

    options = Options()
    options.kind = args.kind
    options.name = args.name
    options.description = args.description
    options.audio_name = args.audio_name
    options.channel = args.channel if args.channel > 0 else 2
    options.use_2d = args.use_2d
    options.random_circuit_ids = args.random_circuit_ids
    options.bitrate = args.bitrate
    options.no_cover = args.no_cover
    options.out = args.out
    options.publish = args.publish
    options.permission = args.permission
    options.accessibility = 2 if args.accessibility == "unlisted" else 1
    options.price = args.price
    options.save_version = args.save_version
    options.delay = args.delay
    if args.image:
        try:
            with open(args.image, "rb") as f:
                options.image_data = to_jpeg(f.read(), os.path.basename(args.image))
        except OSError as e:
            print("%s: could not read %s: %s" % (NAME, args.image, e), file=sys.stderr)
            return 1
        except Fail as f:
            print("%s: %s" % (NAME, f), file=sys.stderr)
            return 1
        options.image = args.image

    session = None
    if args.ns:
        try:
            session = Session.open(args.ns, args.username, args.password, args.token,
                                   args.two_factor, log, args.user_agent)
        except Fail as f:
            print("%s: %s" % (NAME, f), file=sys.stderr)
            return 1

    failed = 0
    for index, path in enumerate(paths):
        if index and options.delay:
            time.sleep(options.delay)
        try:
            run_file(path, options, session, log)
        except Fail as f:
            failed += 1
            print("%s: %s: %s" % (NAME, path, f), file=sys.stderr)
        except (KeyboardInterrupt, EOFError):
            print("\n%s: stopped" % NAME, file=sys.stderr)
            return 1
    print("RESULT ok=%d failed=%d" % (len(paths) - failed, failed))
    return 0 if failed == 0 else 1


# ---------------------------------------------------------------------------------------- window
BG, CARD, INK, DIM = "#150F1A", "#1F1826", "#F3EEF7", "#B8AEC4"
ACCENT, PINK, LINE = "#5018DD", "#F5A9B8", "#3A2E45"
F_BODY = F_BOLD = F_BTN = F_HEAD = F_TITLE = F_SUB = F_MONO = None


def _family(*names):
    have = {f.lower(): f for f in tkfont.families()}
    for n in names:
        if n.lower() in have:
            return have[n.lower()]
    return None


def setup_look(root):
    """Dark purple theme with rounded cards and pill buttons, the same look as the other tools."""
    global F_BODY, F_BOLD, F_BTN, F_HEAD, F_TITLE, F_SUB, F_MONO
    body = (_family("Quicksand") or _family("Segoe UI", "Noto Sans", "DejaVu Sans", "Helvetica", "Arial")
            or "TkDefaultFont")
    head = _family("Baloo 2", "Baloo2") or body
    mono = _family("JetBrains Mono", "DejaVu Sans Mono", "Consolas", "Menlo", "Courier New") or "TkFixedFont"
    F_BODY, F_BOLD, F_BTN = (body, 10), (body, 10, "bold"), (body, 11, "bold")
    F_HEAD, F_TITLE, F_SUB, F_MONO = (head, 14, "bold"), (head, 30, "bold"), (body, 11), (mono, 9)
    root.configure(bg=BG)
    root.option_add("*Font", F_BODY)
    st = ttk.Style(root)
    try:
        st.theme_use("clam")
    except Exception:
        pass
    st.configure(".", background=CARD, foreground=INK, fieldbackground=BG, bordercolor=LINE, lightcolor=LINE,
                 darkcolor=LINE, troughcolor=LINE, focuscolor=CARD, insertcolor=INK, font=F_BODY)
    st.map(".", foreground=[("disabled", "#6e6478")])
    st.configure("TFrame", background=CARD)
    st.configure("Page.TFrame", background=BG)
    st.configure("TLabel", background=CARD, foreground=INK)
    st.configure("TCheckbutton", background=CARD, foreground=INK, indicatorbackground=BG, indicatorforeground=BG)
    st.map("TCheckbutton", background=[("active", CARD)],
           indicatorbackground=[("selected", PINK), ("active", LINE)],
           indicatorforeground=[("selected", BG)])
    st.configure("Page.TCheckbutton", background=BG, foreground=INK, indicatorbackground=BG)
    st.map("Page.TCheckbutton", background=[("active", BG)],
           indicatorbackground=[("selected", PINK), ("active", LINE)],
           indicatorforeground=[("selected", BG)])
    st.configure("TEntry", fieldbackground=BG, foreground=INK, bordercolor=LINE, lightcolor=LINE, darkcolor=LINE,
                 insertcolor=INK, padding=6)
    st.map("TEntry", bordercolor=[("focus", ACCENT)], lightcolor=[("focus", ACCENT)],
           darkcolor=[("focus", ACCENT)])
    st.configure("TCombobox", fieldbackground=BG, foreground=INK, bordercolor=LINE, lightcolor=LINE, darkcolor=LINE,
                 arrowcolor=INK, padding=4)
    st.map("TCombobox", fieldbackground=[("readonly", BG)], foreground=[("readonly", INK)],
           bordercolor=[("focus", ACCENT)], lightcolor=[("focus", ACCENT)], darkcolor=[("focus", ACCENT)])
    st.configure("Vertical.TScrollbar", background=LINE, troughcolor=BG, bordercolor=BG, arrowcolor=INK,
                 lightcolor=LINE, darkcolor=LINE)
    st.map("Vertical.TScrollbar", background=[("active", PINK)])
    st.configure("Horizontal.TProgressbar", background=PINK, troughcolor=LINE, bordercolor=LINE,
                 lightcolor=PINK, darkcolor=PINK)


def _bg_of(w):
    while w is not None:
        b = getattr(w, "_mint_bg", None)
        if b:
            return b
        w = getattr(w, "master", None)
    return BG


def _fill_round(cv, x1, y1, x2, y2, r, color):
    r = max(0, min(r, (x2 - x1) // 2, (y2 - y1) // 2))
    if r < 1:
        cv.create_rectangle(x1, y1, x2, y2, fill=color, outline=color)
        return
    d = 2 * r
    for ox, oy in ((x1, y1), (x2 - d, y1), (x1, y2 - d), (x2 - d, y2 - d)):
        cv.create_oval(ox, oy, ox + d, oy + d, fill=color, outline=color)
    cv.create_rectangle(x1 + r, y1, x2 - r, y2, fill=color, outline=color)
    cv.create_rectangle(x1, y1 + r, x2, y2 - r, fill=color, outline=color)


def _round_rect(cv, x1, y1, x2, y2, r, fill="", outline="", width=0):
    if outline and width and outline != fill:
        _fill_round(cv, x1, y1, x2, y2, r, outline)
        _fill_round(cv, x1 + width, y1 + width, x2 - width, y2 - width, r - width, fill)
    else:
        _fill_round(cv, x1, y1, x2, y2, r, fill or outline)


def card(parent, title=""):
    """A rounded card with a pink title. Returns the frame to put the widgets in."""
    outer = tk.Frame(parent, bg=BG)
    outer._mint_bg = BG
    cv = tk.Canvas(outer, bg=BG, highlightthickness=0, bd=0)
    cv.place(x=0, y=0, relwidth=1, relheight=1)
    inner = ttk.Frame(outer)
    inner._mint_bg = CARD
    inner.grid(row=0, column=0, sticky="nsew", padx=18, pady=(42 if title else 16, 18))
    outer.columnconfigure(0, weight=1)
    outer.rowconfigure(0, weight=1)

    def redraw(_e=None):
        cv.delete("all")
        w, h = outer.winfo_width(), outer.winfo_height()
        if w > 8 and h > 8:
            _round_rect(cv, 2, 2, w - 3, h - 3, 22, fill=CARD, outline=LINE, width=2)
            if title:
                cv.create_text(20, 24, text=title, anchor="w", fill=PINK, font=F_HEAD)
    outer.bind("<Configure>", redraw)
    tk.Misc.lower(cv)
    for name in ("pack", "grid", "place", "pack_forget", "grid_forget", "pack_info", "grid_info"):
        setattr(inner, name, getattr(outer, name))
    return inner


class PillButton(tk.Canvas if tk else object):
    """Rounded button with the hard offset shadow. kind: 0 normal, 1 pink shadow, 2 filled accent."""

    def __init__(self, master, text="", command=None, width=None, kind=0, **kw):
        self._text, self._cmd, self._kind = text, command, kind
        self._font = tkfont.Font(font=F_BTN)
        self._disabled, self._hover, self._down = False, False, False
        self._minw = (width or 0) * self._font.measure("0")
        super().__init__(master, highlightthickness=0, bd=0, bg=_bg_of(master), cursor="hand2")
        self._fit()
        self.bind("<Enter>", lambda e: self._set(hover=True))
        self.bind("<Leave>", lambda e: self._set(hover=False, down=False))
        self.bind("<ButtonPress-1>", lambda e: self._set(down=True))
        self.bind("<ButtonRelease-1>", self._release)
        if kw:
            super().configure(**kw)

    def _fit(self):
        self._pw = max(self._font.measure(self._text) + 40, self._minw + 28)
        self._ph = self._font.metrics("linespace") + 20
        super().configure(width=self._pw + 8, height=self._ph + 8)
        self._draw()

    def _set(self, hover=None, down=None):
        if self._disabled:
            return
        if hover is not None:
            self._hover = hover
        if down is not None:
            self._down = down
        self._draw()

    def _release(self, e):
        was = self._down
        self._set(down=False)
        if was and not self._disabled and 0 <= e.x <= self._pw + 8 and 0 <= e.y <= self._ph + 8 and self._cmd:
            self._cmd()

    def _draw(self):
        k = self._kind
        fill, edge = (ACCENT, ACCENT) if k == 2 else (CARD, LINE)
        rest = PINK if k == 1 else LINE
        lift = PINK if k == 1 else ACCENT
        if self._down:
            sh_col, sh, face = LINE, 4, 3
        elif self._hover:
            sh_col, sh, face = lift, 5, 0
        else:
            sh_col, sh, face = rest, 4, 0
        self.delete("all")
        w, h = self._pw, self._ph
        _round_rect(self, sh, sh, sh + w, sh + h, h // 2, fill=sh_col, outline=sh_col)
        _round_rect(self, face, face, face + w, face + h, h // 2, fill=fill, outline=edge, width=2)
        col = "#6e6478" if self._disabled else ("#FFFFFF" if k == 2 else INK)
        self.create_text(face + w // 2, face + h // 2, text=self._text, fill=col, font=F_BTN)
        super().configure(cursor="arrow" if self._disabled else "hand2")

    def state(self, spec=None):
        if spec is None:
            return ("disabled",) if self._disabled else ()
        for s in ([spec] if isinstance(spec, str) else spec):
            if s == "disabled":
                self._disabled = True
            elif s == "!disabled":
                self._disabled = False
        self._draw()

    def configure(self, cnf=None, **kw):
        kw = dict(cnf or {}, **kw)
        if "text" in kw:
            self._text = kw.pop("text")
        if "command" in kw:
            self._cmd = kw.pop("command")
        if "state" in kw:
            self._disabled = kw.pop("state") == "disabled"
        if "width" in kw:
            self._minw = (kw.pop("width") or 0) * self._font.measure("0")
        if kw:
            super().configure(**kw)
        self._fit()
    config = configure

    def cget(self, key):
        if key == "text":
            return self._text
        if key == "state":
            return "disabled" if self._disabled else "normal"
        return super().cget(key)

    def invoke(self):
        if not self._disabled and self._cmd:
            self._cmd()


# ---------------------------------------------------------------- the system's own file pickers
def _native_tool():
    if not sys.platform.startswith("linux"):
        return None
    kde = "kde" in os.environ.get("XDG_CURRENT_DESKTOP", "").lower()
    for name in (("kdialog", "zenity") if kde else ("zenity", "kdialog")):
        if shutil.which(name):
            return name
    return None


def _native(cmd):
    try:
        r = subprocess.run(cmd, capture_output=True, text=True)
    except Exception:
        return False, None
    if r.returncode == 0:
        return True, r.stdout.strip("\r\n")
    if r.returncode == 1 and not r.stderr.strip():
        return True, ""
    return False, None


def _patterns(filetypes):
    out = []
    for label, pats in (filetypes or []):
        plist = pats.split() if isinstance(pats, str) else list(pats)
        out.append((label, [p if p.startswith("*") else "*" + p for p in plist]))
    return out


def _dir_arg(initialdir, initialfile=""):
    d = initialdir if initialdir and os.path.isdir(initialdir) else os.path.expanduser("~")
    return os.path.join(d, initialfile) if initialfile else d.rstrip("/") + "/"


def ask_open(title="Open", initialdir=None, filetypes=None, **_kw):
    tool = _native_tool()
    if tool == "zenity":
        cmd = ["zenity", "--file-selection", "--title", title, "--filename", _dir_arg(initialdir)]
        for label, pats in _patterns(filetypes):
            cmd.append("--file-filter=%s | %s" % (label, " ".join(pats)))
        ok, txt = _native(cmd)
        if ok:
            return txt
    elif tool == "kdialog":
        flt = "\n".join("%s|%s" % (" ".join(p), l) for l, p in _patterns(filetypes))
        ok, txt = _native(["kdialog", "--title", title, "--getopenfilename", _dir_arg(initialdir)]
                          + ([flt] if flt else []))
        if ok:
            return txt
    return filedialog.askopenfilename(title=title, initialdir=initialdir, filetypes=filetypes or [])


def ask_open_many(title="Open", initialdir=None, filetypes=None, **_kw):
    tool = _native_tool()
    if tool == "zenity":
        cmd = ["zenity", "--file-selection", "--multiple", "--separator", "\n", "--title", title,
               "--filename", _dir_arg(initialdir)]
        for label, pats in _patterns(filetypes):
            cmd.append("--file-filter=%s | %s" % (label, " ".join(pats)))
        ok, txt = _native(cmd)
        if ok:
            return [p for p in txt.splitlines() if p]
    elif tool == "kdialog":
        flt = "\n".join("%s|%s" % (" ".join(p), l) for l, p in _patterns(filetypes))
        ok, txt = _native(["kdialog", "--title", title, "--getopenfilename", _dir_arg(initialdir), "--multiple",
                           "--separate-output"] + ([flt] if flt else []))
        if ok:
            return [p for p in txt.splitlines() if p]
    paths = filedialog.askopenfilenames(title=title, initialdir=initialdir, filetypes=filetypes or [])
    return list(paths or [])


def ask_directory(title="Choose a folder", initialdir=None, **_kw):
    tool = _native_tool()
    if tool == "zenity":
        ok, txt = _native(["zenity", "--file-selection", "--directory", "--title", title,
                           "--filename", _dir_arg(initialdir)])
        if ok:
            return txt
    elif tool == "kdialog":
        ok, txt = _native(["kdialog", "--title", title, "--getexistingdirectory", _dir_arg(initialdir)])
        if ok:
            return txt
    return filedialog.askdirectory(title=title, initialdir=initialdir)


def read_picture(path):
    try:
        size = os.path.getsize(path)
    except OSError as e:
        raise Fail("could not read %s: %s" % (path, e.strerror or e))
    if size > MAX_PICTURE:
        raise Fail("%s is bigger than %d MB" % (os.path.basename(path), MAX_PICTURE // (1024 * 1024)))
    try:
        with open(path, "rb") as f:
            return f.read(MAX_PICTURE + 1)
    except OSError as e:
        raise Fail("could not read %s: %s" % (path, e.strerror or e))


AUDIO_FILETYPES = [("Audio", "*.mp3 *.wav *.flac *.m4a *.aac *.ogg *.opus *.wma *.aiff *.aif *.mp4 *.mkv *.webm"),
                   ("All files", "*.*")]
KINDS = ("Sample Audio chip", "Audio Sampler object")
PERMISSIONS = ("20  UseOnly", "40  EditAndSave", "60  Publish", "80  Charge", "100  Unlimited")


class App(tk.Tk if tk else object):
    def __init__(self):
        super().__init__()
        setup_look(self)
        self.title(NAME)
        self.minsize(720, 640)
        self.geometry("840x%d" % max(680, min(1040, self.winfo_screenheight() - 100)))
        self.q = queue.Queue()
        self.busy = False
        self.files = []
        self._thumb = None
        global ASK_TWO_FACTOR
        ASK_TWO_FACTOR = self.ask_code

        pad = {"padx": 10, "pady": 5}
        outer = ttk.Frame(self, style="Page.TFrame")
        outer.pack(fill="both", expand=True)
        self._canvas = tk.Canvas(outer, highlightthickness=0, borderwidth=0, bg=BG)
        vsb = ttk.Scrollbar(outer, orient="vertical", command=self._canvas.yview)
        self._canvas.configure(yscrollcommand=vsb.set)
        vsb.pack(side="right", fill="y")
        self._canvas.pack(side="left", fill="both", expand=True)
        body = ttk.Frame(self._canvas, style="Page.TFrame")
        body._mint_bg = BG
        win = self._canvas.create_window((0, 0), window=body, anchor="nw")
        body.bind("<Configure>", lambda e: self._canvas.configure(scrollregion=self._canvas.bbox("all")))
        self._canvas.bind("<Configure>", lambda e: self._canvas.itemconfigure(win, width=e.width))
        for ev in ("<MouseWheel>", "<Button-4>", "<Button-5>"):
            self.bind_all(ev, self._on_wheel)

        # --- header
        hd = ttk.Frame(body, style="Page.TFrame")
        hd.pack(fill="x", pady=(22, 10))
        tw = ttk.Frame(hd, style="Page.TFrame")
        tw.pack()
        tk.Label(tw, text=NAME, font=F_TITLE, fg=INK, bg=BG).pack()
        tk.Frame(tw, bg=ACCENT, height=5).pack(fill="x")
        tk.Label(hd, text="Turn a song into a Rec Room invention. It encodes the audio, builds the .htr and "
                          ".inv, and uploads them if a name server is given. Nothing is published unless you "
                          "ask for it.", font=F_SUB, fg=DIM, bg=BG, wraplength=720, justify="center").pack(
            pady=(10, 0))

        # --- audio
        f = card(body, "Audio")
        f.pack(fill="x", **pad)
        ttk.Label(f, text="Songs or recordings (anything ffmpeg reads): one invention is made from each. "
                          "A link is downloaded first with yt-dlp.",
                  foreground=DIM).pack(side="top", anchor="w", padx=6)
        row = ttk.Frame(f)
        row.pack(fill="x", pady=4)
        box = tk.Frame(row, bg=BG, highlightthickness=2, highlightbackground=LINE)
        box.pack(side="left", fill="both", expand=True, padx=(6, 4), pady=2)
        self.file_list = tk.Listbox(box, height=4, bg=BG, fg=INK, selectbackground=ACCENT,
                                    selectforeground="#FFFFFF", relief="flat", bd=0, highlightthickness=0,
                                    font=F_BODY, activestyle="none")
        sb = ttk.Scrollbar(box, orient="vertical", command=self.file_list.yview)
        self.file_list.configure(yscrollcommand=sb.set)
        sb.pack(side="right", fill="y")
        self.file_list.pack(side="left", fill="both", expand=True, padx=4, pady=4)
        side = ttk.Frame(row)
        side.pack(side="right", fill="y", padx=(0, 4), pady=2)
        PillButton(side, text="Add files...", command=self.add_files).pack(pady=2)
        PillButton(side, text="Add link...", command=self.add_links).pack(pady=2)
        PillButton(side, text="Remove", width=7, command=self.remove_file).pack(pady=2)
        PillButton(side, text="Clear", width=7, command=self.clear_files).pack(pady=2)
        wf = ttk.Frame(f)
        wf.pack(side="top", fill="x", pady=(0, 4))
        ttk.Label(wf, text="wait between files", foreground=DIM).pack(side="left", padx=(6, 4))
        self.delay = tk.StringVar(value="10")
        ttk.Entry(wf, textvariable=self.delay, width=5).pack(side="left")
        ttk.Label(wf, text="seconds, when there is more than one (0 = no wait)", foreground=DIM).pack(
            side="left", padx=6)

        # --- invention
        iv = card(body, "Invention")
        iv.pack(fill="x", **pad)
        ttk.Label(iv, text="kind", width=11).grid(row=0, column=0, sticky="w", padx=(8, 4), pady=4)
        self.kind = tk.StringVar(value=KINDS[0])
        self._kind_box = ttk.Combobox(iv, textvariable=self.kind, values=KINDS, state="readonly", width=24)
        self._kind_box.grid(row=0, column=1, sticky="w", padx=4, pady=4)
        self._kind_box.bind("<<ComboboxSelected>>", lambda e: self._kind_changed())
        ttk.Label(iv, text="a chip goes on a circuit board; a sampler is its own object",
                  foreground=DIM).grid(row=0, column=2, columnspan=2, sticky="w", padx=8)
        ttk.Label(iv, text="name", width=11).grid(row=1, column=0, sticky="w", padx=(8, 4), pady=4)
        self.name = tk.StringVar()
        ttk.Entry(iv, textvariable=self.name).grid(row=1, column=1, columnspan=2, sticky="ew", padx=4, pady=4)
        self.name_count = tk.StringVar(value="")
        ttk.Label(iv, textvariable=self.name_count, foreground=DIM, width=8).grid(row=1, column=3, padx=(4, 8))
        ttk.Label(iv, text="description", width=11).grid(row=2, column=0, sticky="nw", padx=(8, 4), pady=4)
        self.desc = tk.Text(iv, height=3, wrap="word", font=F_BODY, bg=BG, fg=INK, insertbackground=INK,
                            relief="flat", bd=0, padx=8, pady=6, highlightthickness=2,
                            highlightbackground=LINE, highlightcolor=ACCENT)
        self.desc.grid(row=2, column=1, columnspan=2, sticky="ew", padx=4, pady=4)
        self.desc.insert("1.0", DEFAULT_DESCRIPTION)
        self.desc_count = tk.StringVar(value="%d/512" % len(DEFAULT_DESCRIPTION))
        self._desc_label = tk.Label(iv, textvariable=self.desc_count, fg=DIM, bg=CARD, font=F_BODY)
        self._desc_label.grid(row=2, column=3, sticky="n", padx=(4, 8), pady=8)
        self.desc.bind("<KeyRelease>", lambda e: self._counts())
        self.name.trace_add("write", lambda *a: self._counts())
        ttk.Label(iv, text="chip audio name", width=15).grid(row=3, column=0, sticky="w", padx=(8, 4), pady=4)
        self.audio_name = tk.StringVar()
        self._audio_entry = ttk.Entry(iv, textvariable=self.audio_name)
        self._audio_entry.grid(row=3, column=1, sticky="ew", padx=4, pady=4)
        ttk.Label(iv, text="blank = the file's name", foreground=DIM).grid(row=3, column=2, columnspan=2,
                                                                          sticky="w", padx=8)
        ttk.Label(iv, text="sampler channel", width=15).grid(row=4, column=0, sticky="w", padx=(8, 4), pady=4)
        self.channel = tk.StringVar(value="2")
        ttk.Entry(iv, textvariable=self.channel, width=6).grid(row=4, column=1, sticky="w", padx=4, pady=4)
        self.use_2d = tk.BooleanVar(value=False)
        ttk.Checkbutton(iv, text="play as 2D audio", variable=self.use_2d).grid(row=4, column=2, sticky="w",
                                                                               padx=8)
        ttk.Label(iv, text="bitrate", width=11).grid(row=5, column=0, sticky="w", padx=(8, 4), pady=4)
        self.bitrate = tk.StringVar(value="96")
        ttk.Entry(iv, textvariable=self.bitrate, width=6).grid(row=5, column=1, sticky="w", padx=4, pady=4)
        ttk.Label(iv, text="kbps, Opus (96 is what the app uses)", foreground=DIM).grid(
            row=5, column=2, columnspan=2, sticky="w", padx=8)
        iv.columnconfigure(1, weight=1)
        iv.columnconfigure(2, weight=1)

        # --- picture
        pc = card(body, "Picture (optional)")
        pc.pack(fill="x", **pad)
        left = ttk.Frame(pc)
        left.grid(row=0, column=0, rowspan=2, sticky="nw", padx=(8, 10), pady=4)
        holder = tk.Frame(left, width=210, height=150, bg=BG, highlightthickness=2, highlightbackground=LINE)
        holder.pack()
        holder.pack_propagate(False)
        self.pic = tk.Label(holder, bg=BG, fg=DIM, font=F_SUB, text="no picture")
        self.pic.pack(fill="both", expand=True)
        right = ttk.Frame(pc)
        right.grid(row=0, column=1, sticky="new")
        self.image_path = tk.StringVar()
        self.image_path.trace_add("write", lambda *a: self.refresh_picture())
        ttk.Entry(right, textvariable=self.image_path).grid(row=0, column=0, sticky="ew", padx=(0, 4), pady=2)
        PillButton(right, text="Browse...", command=self.browse_image).grid(row=0, column=1, padx=2)
        PillButton(right, text="Clear", width=6, command=lambda: self.image_path.set("")).grid(row=0, column=2,
                                                                                               padx=(2, 0))
        right.columnconfigure(0, weight=1)
        self.no_cover = tk.BooleanVar(value=False)
        ttk.Checkbutton(right, text="ignore the cover art inside the audio", variable=self.no_cover,
                        command=self.refresh_picture).grid(row=1, column=0, columnspan=3, sticky="w",
                                                           pady=(6, 2))
        self.pic_note = tk.StringVar(value="")
        ttk.Label(pc, textvariable=self.pic_note, foreground=DIM, wraplength=480, justify="left").grid(
            row=1, column=1, sticky="nw", pady=(4, 4))
        pc.columnconfigure(1, weight=1)

        # --- output
        oc = card(body, "Files when nothing is uploaded")
        oc.pack(fill="x", **pad)
        ttk.Label(oc, text="folder", width=11).grid(row=0, column=0, sticky="w", padx=(8, 4), pady=4)
        self.out = tk.StringVar(value="out")
        ttk.Entry(oc, textvariable=self.out).grid(row=0, column=1, sticky="ew", padx=4, pady=4)
        PillButton(oc, text="Browse...", command=self.browse_out).grid(row=0, column=2, padx=(2, 8))
        ttk.Label(oc, text="used when no name server is given: the .htr, .inv and picture are kept here",
                  foreground=DIM).grid(row=1, column=0, columnspan=3, sticky="w", padx=8, pady=(0, 5))
        oc.columnconfigure(1, weight=1)

        # --- account
        ac = card(body, "Account and server")
        ac.pack(fill="x", **pad)
        ttk.Label(ac, text="name server", width=11).grid(row=0, column=0, sticky="w", padx=(8, 4), pady=2)
        self.server = tk.StringVar(value="ns.recflare.net")
        ttk.Entry(ac, textvariable=self.server).grid(row=0, column=1, columnspan=3, sticky="ew", padx=4, pady=2)
        ttk.Label(ac, text="username", width=11).grid(row=1, column=0, sticky="w", padx=(8, 4), pady=2)
        self.username = tk.StringVar()
        ttk.Entry(ac, textvariable=self.username).grid(row=1, column=1, sticky="ew", padx=4, pady=2)
        ttk.Label(ac, text="password", width=9).grid(row=1, column=2, sticky="w", padx=(8, 4), pady=2)
        self.password = tk.StringVar()
        ttk.Entry(ac, textvariable=self.password, show="*").grid(row=1, column=3, sticky="ew", padx=(4, 8), pady=2)
        ttk.Label(ac, text="bearer token", width=11).grid(row=2, column=0, sticky="w", padx=(8, 4), pady=2)
        self.token = tk.StringVar()
        ttk.Entry(ac, textvariable=self.token).grid(row=2, column=1, columnspan=3, sticky="ew", padx=(4, 8), pady=2)
        ttk.Label(ac, text="2FA code", width=11).grid(row=3, column=0, sticky="w", padx=(8, 4), pady=2)
        self.two_factor = tk.StringVar()
        ttk.Entry(ac, textvariable=self.two_factor, width=14).grid(row=3, column=1, sticky="w", padx=4, pady=2)
        ttk.Label(ac, text="blank = asked when the login needs it", foreground=DIM).grid(
            row=3, column=2, columnspan=2, sticky="w", padx=8)
        ttk.Label(ac, text="Leave the name server empty to build the files without uploading. The password goes "
                           "to the name server's Auth service; a bearer token can be used instead.",
                  foreground=DIM, wraplength=720, justify="left").grid(row=4, column=0, columnspan=4, sticky="w",
                                                                      padx=8, pady=(2, 5))
        ac.columnconfigure(1, weight=1)
        ac.columnconfigure(3, weight=1)

        # --- publishing
        pb = card(body, "Publish (optional)")
        pb.pack(fill="x", **pad)
        self.publish_on = tk.BooleanVar(value=False)
        ttk.Checkbutton(pb, text="publish the invention after saving it", variable=self.publish_on).grid(
            row=0, column=0, columnspan=4, sticky="w", padx=8, pady=(4, 2))
        ttk.Label(pb, text="permission", width=11).grid(row=1, column=0, sticky="w", padx=(8, 4), pady=2)
        self.permission = tk.StringVar(value=PERMISSIONS[0])
        ttk.Combobox(pb, textvariable=self.permission, values=PERMISSIONS, state="readonly", width=17).grid(
            row=1, column=1, sticky="w", padx=4, pady=2)
        ttk.Label(pb, text="who can find it", width=14).grid(row=1, column=2, sticky="w", padx=(10, 4), pady=2)
        self.access = tk.StringVar(value="public")
        ttk.Combobox(pb, textvariable=self.access, values=("public", "unlisted"), state="readonly",
                     width=10).grid(row=1, column=3, sticky="w", padx=(4, 8), pady=2)
        ttk.Label(pb, text="price", width=11).grid(row=2, column=0, sticky="w", padx=(8, 4), pady=(2, 4))
        self.price = tk.StringVar(value="0")
        ttk.Entry(pb, textvariable=self.price, width=10).grid(row=2, column=1, sticky="w", padx=4, pady=(2, 4))
        ttk.Label(pb, text="used when permission is Charge (80)", foreground=DIM).grid(
            row=2, column=2, columnspan=2, sticky="w", padx=10, pady=(2, 4))

        # --- buttons
        b = ttk.Frame(body, style="Page.TFrame")
        b.pack(fill="x", **pad)
        self.btn_convert = PillButton(b, text="Convert", kind=2, command=self.do_convert)
        self.btn_convert.pack(side="left", padx=3)
        self.btn_reset = PillButton(b, text="Reset", kind=1, command=self.reset_all)
        self.btn_reset.pack(side="left", padx=3)
        self.bar = ttk.Progressbar(b, mode="indeterminate", length=140)
        self.bar.pack(side="right", padx=3)

        # --- log
        self.log = scrolledtext.ScrolledText(body, height=11, state="disabled", font=F_MONO, bg=CARD, fg=DIM,
                                             insertbackground=INK, relief="flat", bd=0, padx=12, pady=10,
                                             highlightthickness=2, highlightbackground=LINE, highlightcolor=LINE)
        self.log.pack(fill="both", expand=True, **pad)
        try:
            self.log.vbar.configure(bg=LINE, troughcolor=BG, activebackground=PINK, highlightthickness=0, bd=0,
                                    relief="flat", width=12)
        except Exception:
            pass
        self._kind_changed()
        self._counts()
        self.append("Ready. Add some audio, then Convert.\n")
        self._pump_id = self.after(100, self.pump)

    # ----- the scrollable page
    def _on_wheel(self, e):
        try:
            if e.widget.winfo_toplevel() is not self or str(e.widget).startswith(str(self.log)):
                return
        except Exception:
            return
        if self._canvas.yview() == (0.0, 1.0):
            return
        if getattr(e, "num", None) == 4:
            d = -1
        elif getattr(e, "num", None) == 5:
            d = 1
        else:
            d = -1 if e.delta > 0 else 1
        self._canvas.yview_scroll(d, "units")

    # ----- the files
    def add_files(self):
        paths = ask_open_many(title="Choose audio", filetypes=AUDIO_FILETYPES)
        for p in paths:
            if p and p not in self.files:
                self.files.append(p)
        self._refresh_files()

    def add_links(self):
        if self.busy:
            return
        text = self.ask_link()
        if not text:
            return
        links = [w for w in re.split(r"\s+", text.strip()) if w]
        bad = [w for w in links if not is_url(w)]
        if bad:
            messagebox.showerror("Not a link", "%s is not an http:// or https:// link" % bad[0])
            return
        self.set_busy(True)

        def work():
            log = lambda line: self.q.put(line + "\n")
            folder = os.path.join(self.out.get().strip() or "out", "audio")
            try:
                for link in links:
                    path = download_audio(link, folder, log)
                    log("  saved %s" % os.path.basename(path))
                    self.q.put(("file", path))
            except Fail as f:
                log("ERROR: %s" % f)
            except Exception:
                log("ERROR: %s" % traceback.format_exc())
            finally:
                self.q.put(None)

        threading.Thread(target=work, daemon=True).start()

    def ask_link(self):
        """A small box for one or more links; returns what was typed, or ""."""
        holder = {"text": ""}

        def show():
            top = tk.Toplevel(self)
            top.title("Add a link")
            top.configure(bg=BG)
            top.transient(self)
            top.resizable(False, False)
            frame = tk.Frame(top, bg=CARD, highlightthickness=2, highlightbackground=LINE)
            frame.pack(fill="both", expand=True, padx=10, pady=10)
            tk.Label(frame, text="A song's link, or several separated by spaces. YouTube, SoundCloud, "
                                 "Bandcamp and the other sites yt-dlp reads all work.",
                     bg=CARD, fg=INK, font=F_BODY, wraplength=420, justify="left").pack(
                anchor="w", padx=14, pady=(12, 6))
            var = tk.StringVar()
            entry = ttk.Entry(frame, textvariable=var, width=54, font=F_BODY)
            entry.pack(padx=14, pady=6, fill="x")
            entry.focus_set()
            try:
                clip = self.clipboard_get()
                if is_url(clip.strip()):
                    var.set(clip.strip())
                    entry.icursor("end")
            except Exception:
                pass
            row = tk.Frame(frame, bg=CARD)
            row._mint_bg = CARD
            row.pack(pady=(2, 12))

            def ok(_=None):
                holder["text"] = var.get()
                top.destroy()

            def cancel(_=None):
                top.destroy()

            PillButton(row, text="Download", kind=2, command=ok).pack(side="left", padx=4)
            PillButton(row, text="Cancel", command=cancel).pack(side="left", padx=4)
            entry.bind("<Return>", ok)
            top.bind("<Escape>", cancel)
            top.protocol("WM_DELETE_WINDOW", cancel)
            top.update_idletasks()
            top.geometry("+%d+%d" % (self.winfo_rootx() + (self.winfo_width() - top.winfo_width()) // 2,
                                     self.winfo_rooty() + 140))
            top.grab_set()
            self.wait_window(top)

        show()
        return holder["text"]

    def remove_file(self):
        for index in reversed(self.file_list.curselection()):
            del self.files[index]
        self._refresh_files()

    def clear_files(self):
        self.files = []
        self._refresh_files()

    def _refresh_files(self):
        self.file_list.delete(0, "end")
        for p in self.files:
            self.file_list.insert("end", os.path.basename(p))
        if self.files and not self.name.get().strip():
            self.name.set(Names.stem(self.files[0]))
        self._counts()

    def browse_image(self):
        current = self.image_path.get().strip()
        p = ask_open(title="Choose the invention's picture",
                     initialdir=os.path.dirname(current) or (os.path.dirname(self.files[0]) if self.files else None),
                     filetypes=[("Images", "*.png *.jpg *.jpeg *.webp *.bmp *.gif"), ("All files", "*.*")])
        if p:
            self.image_path.set(p)

    def browse_out(self):
        p = ask_directory(title="Where the files go", initialdir=self.out.get().strip() or None)
        if p:
            self.out.set(p)

    # ----- details
    def _counts(self):
        n = len(self.name.get())
        self.name_count.set("%d chars" % n if n else "")
        d = self.desc.get("1.0", "end-1c")
        self.desc_count.set("%d/512" % len(d))
        try:
            self._desc_label.configure(fg=PINK if len(d) > 512 else DIM)
        except Exception:
            pass

    def _kind_changed(self):
        chip = self.kind.get() == KINDS[0]
        try:
            self._audio_entry.configure(state="normal" if chip else "disabled")
        except Exception:
            pass

    # ----- the picture preview
    def _show_text(self, text):
        self._thumb = None
        self.pic.configure(image="", text=text, fg=DIM)

    def _show_picture(self, data, label):
        try:
            from PIL import Image, ImageTk
        except ImportError:
            self._show_text("no preview\n(Pillow)")
            self.pic_note.set("%s (install Pillow to preview it)" % label)
            return
        try:
            im = Image.open(io.BytesIO(data))
            im.load()
            size = im.size
            im.thumbnail((206, 146))
            self._thumb = ImageTk.PhotoImage(im)
            self.pic.configure(image=self._thumb, text="", fg=DIM)
            self.pic_note.set("%s (%dx%d)" % (label, size[0], size[1]))
        except Exception:
            self._show_text("not a picture")
            self.pic_note.set("%s is not a picture I can read" % label)

    def refresh_picture(self):
        if self.no_cover.get():
            self._show_text("no picture")
            self.pic_note.set("the audio's own cover art is not used")
            return
        path = self.image_path.get().strip()
        if path:
            try:
                data = read_picture(path)
            except Fail as f:
                self._show_text("cannot read it")
                self.pic_note.set(str(f))
                return
            self._show_picture(data, os.path.basename(path))
            return
        if not self.files:
            self._show_text("no picture")
            self.pic_note.set("no picture chosen; the cover art inside the audio is used when there is any.")
            return
        data = None
        for p in self.files:
            data = cover_from(p)
            if data:
                break
        if data:
            self._show_picture(data, "cover art from %s" % os.path.basename(p))
        else:
            self._show_text("no picture")
            self.pic_note.set("no cover art found in the audio; on RecFlare the default picture is used.")

    # ----- the conversion
    def build_options(self):
        if not self.files:
            raise Fail("add an audio file first")
        description = self.desc.get("1.0", "end-1c")
        if len(description) > 512:
            raise Fail("the description is %d characters long, and the server allows 512" % len(description))
        try:
            bitrate = int(self.bitrate.get().strip() or 96)
            channel = int(self.channel.get().strip() or 2)
            price = int(self.price.get().strip() or 0)
            delay = int(self.delay.get().strip() or 0)
        except ValueError:
            raise Fail("the bitrate, channel, price and wait must be whole numbers")
        if not 8 <= bitrate <= 256:
            raise Fail("the bitrate must be between 8 and 256 kbps")
        if channel < 1:
            raise Fail("the sampler channel must be 1 or more")
        if delay < 0 or delay > 3600:
            raise Fail("the wait between files must be between 0 and 3600 seconds")

        o = Options()
        o.kind = "chip" if self.kind.get() == KINDS[0] else "sampler"
        o.name = self.name.get().strip() or None
        o.description = description
        o.audio_name = self.audio_name.get().strip() or None
        o.channel = channel
        o.use_2d = self.use_2d.get()
        o.bitrate = bitrate
        o.no_cover = self.no_cover.get()
        o.out = self.out.get().strip() or "out"
        o.publish = self.publish_on.get()
        o.permission = int(self.permission.get().split()[0])
        o.accessibility = 2 if self.access.get() == "unlisted" else 1
        o.price = price
        o.save_version = SAVE_VERSION
        o.delay = delay
        path = self.image_path.get().strip()
        if path:
            data = read_picture(path)
            o.image = path
            o.image_data = to_jpeg(data, os.path.basename(path))
        return o

    def do_convert(self):
        if self.busy:
            return
        try:
            options = self.build_options()
        except Fail as f:
            messagebox.showerror("Cannot convert that", str(f))
            return
        username, password = self.username.get().strip(), self.password.get()
        token = self.token.get().strip()
        ns = self.server.get().strip()
        if ns and not token and not (username and password):
            messagebox.showerror("Cannot convert that", "give a username and a password, or a bearer token")
            return
        files = list(self.files)
        self.set_busy(True)

        def work():
            log = lambda line: self.q.put(line + "\n")
            done, failed = 0, 0
            try:
                session = Session.open(ns, username, password, token, self.two_factor.get().strip(), log) if ns else None
                for n, path in enumerate(files, 1):
                    if n > 1 and options.delay > 0:
                        log("waiting %d s before the next file ..." % options.delay)
                        time.sleep(options.delay)
                    if len(files) > 1:
                        log("--- %s ---" % os.path.basename(path))
                    per = Options()
                    per.__dict__.update(options.__dict__)
                    if len(files) > 1 and not options.name:
                        per.name = None
                    try:
                        run_file(path, per, session, log)
                        done += 1
                    except Fail as f:
                        failed += 1
                        log("ERROR: %s" % f)
                    except Exception:
                        failed += 1
                        log("ERROR: %s" % traceback.format_exc())
                log("%d of %d done%s." % (done, len(files), "" if not failed else ", %d failed" % failed))
            except Fail as f:
                log("ERROR: %s" % f)
            except Exception:
                log("ERROR: %s" % traceback.format_exc())
            finally:
                self.q.put(None)

        threading.Thread(target=work, daemon=True).start()

    def reset_all(self):
        self.files = []
        self._refresh_files()
        self.name.set("")
        self.desc.delete("1.0", "end")
        self.desc.insert("1.0", DEFAULT_DESCRIPTION)
        self.audio_name.set("")
        self.image_path.set("")
        self.no_cover.set(False)
        self._kind_changed()
        self._counts()
        self.refresh_picture()
        self.log.configure(state="normal")
        self.log.delete("1.0", "end")
        self.log.configure(state="disabled")
        self.append("Ready. Add some audio, then Convert.\n")

    # ----- the two-factor code, asked on the window's thread
    def ask_code(self, question):
        answer = {"code": ""}
        done = threading.Event()
        self.q.put(("ask", question, answer, done))
        done.wait()
        return answer["code"]

    def show_code_box(self, question, answer, done):
        def show():
            top = tk.Toplevel(self)
            top.title("Two-factor code")
            top.configure(bg=BG)
            top.transient(self)
            top.resizable(False, False)
            frame = tk.Frame(top, bg=CARD, highlightthickness=2, highlightbackground=LINE)
            frame.pack(fill="both", expand=True, padx=10, pady=10)
            tk.Label(frame, text=question, bg=CARD, fg=INK, font=F_BODY, wraplength=360, justify="left").pack(
                anchor="w", padx=14, pady=(12, 4))
            var = tk.StringVar()
            entry = ttk.Entry(frame, textvariable=var, width=24, justify="center", font=F_BTN)
            entry.pack(padx=14, pady=6)
            entry.focus_set()
            row = tk.Frame(frame, bg=CARD)
            row._mint_bg = CARD
            row.pack(pady=(2, 12))

            def ok(_=None):
                answer["code"] = var.get()
                done.set()
                top.destroy()

            def cancel(_=None):
                done.set()
                top.destroy()

            PillButton(row, text="OK", kind=2, command=ok).pack(side="left", padx=4)
            PillButton(row, text="Cancel", command=cancel).pack(side="left", padx=4)
            entry.bind("<Return>", ok)
            top.bind("<Escape>", cancel)
            top.protocol("WM_DELETE_WINDOW", cancel)
            top.update_idletasks()
            top.geometry("+%d+%d" % (self.winfo_rootx() + (self.winfo_width() - top.winfo_width()) // 2,
                                     self.winfo_rooty() + 120))
            top.grab_set()

        show()

    # ----- the log and the busy state
    def destroy(self):
        try:
            self.after_cancel(self._pump_id)
        except Exception:
            pass
        super().destroy()

    def append(self, text):
        self.log.configure(state="normal")
        self.log.insert("end", text if text.endswith("\n") else text + "\n")
        self.log.see("end")
        self.log.configure(state="disabled")

    def pump(self):
        try:
            while True:
                item = self.q.get_nowait()
                if item is None:
                    self.set_busy(False)
                elif isinstance(item, tuple) and item[0] == "file":
                    if item[1] not in self.files:
                        self.files.append(item[1])
                    self._refresh_files()
                elif isinstance(item, tuple):
                    self.show_code_box(*item[1:])
                else:
                    self.append(item)
        except queue.Empty:
            pass
        self._pump_id = self.after(100, self.pump)

    def set_busy(self, busy):
        self.busy = busy
        state = "disabled" if busy else "!disabled"
        for w in (self.btn_convert, self.btn_reset):
            w.config(state=state)
        if busy:
            self.bar.start(12)
        else:
            self.bar.stop()


def open_window():
    App().mainloop()


def entry_point(argv=None):
    argv = sys.argv[1:] if argv is None else argv
    if argv:                                  # arguments: the command line
        return main(argv)
    if tk is None:
        print("tkinter is missing, so the window can't open. Use the command line "
              "(python3 inventor.py --help).", file=sys.stderr)
        return 1
    try:
        open_window()
    except tk.TclError as e:
        print("%s: the window could not open (%s). Use the command line: python3 inventor.py --help"
              % (NAME, e), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    try:
        sys.exit(entry_point())
    except KeyboardInterrupt:
        print("\n%s: stopped" % NAME, file=sys.stderr)
