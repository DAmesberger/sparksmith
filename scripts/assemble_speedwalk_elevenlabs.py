#!/usr/bin/env python3
"""Assemble the Beta 2 YouTube speedwalk from its script, ElevenLabs narration and chapter clips.

The script (docs/launch/beta2-speedwalk-script.md) is the one source: each chapter carries a
`<!-- speedwalk: ... -->` cue line and a fenced ```narration block. This helper

  plan   lists chapters, word and character counts, spoken-length estimates and cache state.
         Never touches the network. This is the default command.
  tts    synthesizes the narration of every chapter whose MP3 is not cached yet. It is the only
         command that calls ElevenLabs, and it refuses to run without --yes.
  srt    writes captions and YouTube chapter timestamps from the cached MP3 lengths (or, with
         --estimate, from the cue start times in the script).
  mux    renders each chapter (clip + narration, lower-third title), concatenates them,
         normalizes loudness to -14 LUFS and writes the 1080p master with soft captions.

Narration MP3s are cached by a SHA-256 of (voice id, model, voice settings, text), so editing one
chapter re-synthesizes only that chapter.

Credentials stay on disk, never in the repository:
  ~/.config/sparksmith/elevenlabs-api-key    the API key (one line)
  ~/.config/sparksmith/elevenlabs-voice-id   the cloned voice id (one line), or --voice-id

Only the Python standard library is used. `mux` needs ffmpeg and ffprobe on PATH
(for example inside `nix shell nixpkgs#ffmpeg`).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
DEFAULT_SCRIPT = REPO / "docs/launch/beta2-speedwalk-script.md"
DEFAULT_WORK = REPO / "target/speedwalk"
CONFIG = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "sparksmith"
API = "https://api.elevenlabs.io/v1/text-to-speech/{voice}?output_format=mp3_44100_128"
MODEL = "eleven_multilingual_v2"
# Steady, articulate delivery for technical narration; changing any value invalidates the cache.
VOICE_SETTINGS = {"stability": 0.5, "similarity_boost": 0.8, "style": 0.25, "use_speaker_boost": True}
WORDS_PER_MINUTE = 160  # measured pace of an enthusiastic but clear explainer read
LEAD_IN = 0.35  # seconds of picture before the voice starts in each chapter
TAIL = 0.6  # seconds of picture after the voice ends
MAX_CHAPTER_CHARS = 5000  # ElevenLabs request limit per call stays well above this
FONT = REPO / "crates/ui/assets/fonts/ibm-plex-sans/IBMPlexSans-Variable.ttf"

CUE = re.compile(r"<!--\s*speedwalk:(?P<attrs>.*?)-->")
ATTR = re.compile(r'(\w+)=("([^"]*)"|\S+)')


@dataclass
class Chapter:
    number: int
    id: str
    start: float
    target: float
    clip: str
    title: str
    narration: str

    def words(self) -> int:
        return len(self.narration.split())

    def estimate(self) -> float:
        return self.words() * 60.0 / WORDS_PER_MINUTE


def timestamp(text: str) -> float:
    parts = [float(p) for p in text.split(":")]
    seconds = 0.0
    for part in parts:
        seconds = seconds * 60 + part
    return seconds


def parse_script(path: Path) -> list[Chapter]:
    lines = path.read_text(encoding="utf-8").splitlines()
    chapters: list[Chapter] = []
    pending: dict[str, str] | None = None
    i = 0
    while i < len(lines):
        line = lines[i]
        cue = CUE.search(line)
        if cue:
            if pending is not None:
                raise SystemExit(f"{path}:{i + 1}: cue before the previous chapter's narration")
            pending = {m.group(1): m.group(3) if m.group(3) is not None else m.group(2)
                       for m in ATTR.finditer(cue.group("attrs"))}
            for key in ("id", "start", "target", "clip", "title"):
                if key not in pending:
                    raise SystemExit(f"{path}:{i + 1}: speedwalk cue lacks {key}=")
        elif line.strip() == "```narration":
            if pending is None:
                raise SystemExit(f"{path}:{i + 1}: narration without a speedwalk cue")
            body: list[str] = []
            i += 1
            while i < len(lines) and lines[i].strip() != "```":
                body.append(lines[i].strip())
                i += 1
            if i == len(lines):
                raise SystemExit(f"{path}: unclosed narration block in {pending['id']}")
            text = " ".join(" ".join(body).split())
            if not text or len(text) > MAX_CHAPTER_CHARS:
                raise SystemExit(f"{pending['id']}: narration must be 1..{MAX_CHAPTER_CHARS} characters")
            chapters.append(Chapter(len(chapters) + 1, pending["id"], timestamp(pending["start"]),
                                    float(pending["target"]), pending["clip"], pending["title"], text))
            pending = None
        i += 1
    if pending is not None:
        raise SystemExit(f"{path}: chapter {pending['id']} has no narration block")
    if not chapters:
        raise SystemExit(f"{path}: no speedwalk chapters found")
    ids = [c.id for c in chapters]
    if len(set(ids)) != len(ids):
        raise SystemExit(f"{path}: chapter ids repeat")
    return chapters


def read_secret(name: str) -> str:
    path = CONFIG / name
    try:
        value = path.read_text(encoding="utf-8").strip()
    except FileNotFoundError:
        raise SystemExit(f"{path} is missing; write the value on one line (chmod 600)") from None
    if not value or "\n" in value:
        raise SystemExit(f"{path} must hold one non-empty line")
    return value


def voice_id(args: argparse.Namespace) -> str:
    return args.voice_id or read_secret("elevenlabs-voice-id")


def cache_key(voice: str, text: str) -> str:
    payload = json.dumps({"voice": voice, "model": MODEL, "settings": VOICE_SETTINGS, "text": text},
                         sort_keys=True).encode()
    return hashlib.sha256(payload).hexdigest()[:20]


def cached_mp3(work: Path, voice: str, chapter: Chapter) -> Path:
    return work / "narration" / f"{chapter.id}-{cache_key(voice, chapter.narration)}.mp3"


def probe_seconds(path: Path) -> float:
    out = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration",
                          "-of", "default=nw=1:nk=1", str(path)],
                         check=True, capture_output=True, text=True).stdout.strip()
    return float(out)


def fmt(seconds: float, srt: bool = False) -> str:
    ms = int(round(seconds * 1000))
    h, ms = divmod(ms, 3_600_000)
    m, ms = divmod(ms, 60_000)
    s, ms = divmod(ms, 1000)
    if srt:
        return f"{h:02d}:{m:02d}:{s:02d},{ms:03d}"
    return f"{h}:{m:02d}:{s:02d}" if h else f"{m}:{s:02d}"


def cmd_plan(args: argparse.Namespace, chapters: list[Chapter]) -> None:
    voice = args.voice_id or _optional_secret("elevenlabs-voice-id")
    total_chars = total_est = 0.0
    print(f"{'#':>2}  {'start':>5}  {'target':>6}  {'est.':>5}  {'words':>5}  {'chars':>5}  cache  id")
    for c in chapters:
        state = "-"
        if voice:
            state = "hit" if cached_mp3(args.work, voice, c).is_file() else "miss"
        total_chars += len(c.narration)
        total_est += c.estimate()
        print(f"{c.number:>2}  {fmt(c.start):>5}  {c.target:>5.0f}s  {c.estimate():>4.0f}s  "
              f"{c.words():>5}  {len(c.narration):>5}  {state:>5}  {c.id}")
        if abs(c.estimate() - c.target) > max(6.0, 0.2 * c.target):
            print(f"      ! {c.id}: estimated {c.estimate():.0f}s against a {c.target:.0f}s slot")
    print(f"total: {len(chapters)} chapters, ~{fmt(total_est)} spoken, {int(total_chars)} characters "
          f"(ElevenLabs bills per character; only cache misses are sent)")
    if not voice:
        print("cache state unknown: no voice id given and none configured")


def _optional_secret(name: str) -> str | None:
    path = CONFIG / name
    return path.read_text(encoding="utf-8").strip() or None if path.is_file() else None


def cmd_tts(args: argparse.Namespace, chapters: list[Chapter]) -> None:
    if not args.yes:
        raise SystemExit("tts sends text to ElevenLabs and is billed; run `plan` first, then pass --yes")
    key = read_secret("elevenlabs-api-key")
    voice = voice_id(args)
    if not re.fullmatch(r"[A-Za-z0-9]{8,64}", voice):
        raise SystemExit("the voice id should be the alphanumeric id shown in ElevenLabs")
    selected = [c for c in chapters if not args.only or c.id in args.only]
    for c in selected:
        out = cached_mp3(args.work, voice, c)
        if out.is_file():
            print(f"cached  {c.id}")
            continue
        out.parent.mkdir(parents=True, exist_ok=True)
        body = json.dumps({"text": c.narration, "model_id": MODEL,
                           "voice_settings": VOICE_SETTINGS}).encode()
        request = urllib.request.Request(API.format(voice=voice), data=body, method="POST", headers={
            "xi-api-key": key, "Content-Type": "application/json", "Accept": "audio/mpeg"})
        try:
            with urllib.request.urlopen(request, timeout=180) as response:
                audio = response.read()
        except urllib.error.HTTPError as error:
            detail = error.read(500).decode("utf-8", "replace")
            raise SystemExit(f"{c.id}: ElevenLabs answered {error.code}: {detail}") from None
        if len(audio) < 1024:
            raise SystemExit(f"{c.id}: ElevenLabs returned {len(audio)} bytes, not an MP3")
        partial = out.with_suffix(".part")
        partial.write_bytes(audio)
        partial.replace(out)  # a failed run never leaves a truncated cache entry
        print(f"spoke   {c.id} ({len(c.narration)} characters)")


def chapter_lengths(args: argparse.Namespace, chapters: list[Chapter]) -> list[tuple[float, float]]:
    """(chapter start, voice length) per chapter, measured from the cache or estimated."""
    if args.estimate:
        # Keep the skeleton inside each slot so planned cues never overlap the next chapter.
        return [(c.start, min(c.estimate(), max(1.0, c.target - LEAD_IN - TAIL))) for c in chapters]
    voice = voice_id(args)
    out, at = [], 0.0
    for c in chapters:
        mp3 = cached_mp3(args.work, voice, c)
        if not mp3.is_file():
            raise SystemExit(f"{c.id}: no narration cached; run tts first or pass --estimate")
        spoken = probe_seconds(mp3)
        out.append((at, spoken))
        at += max(spoken + LEAD_IN + TAIL, c.target if args.hold_target else 0.0)
    return out


def sentences(text: str) -> list[str]:
    parts = re.split(r"(?<=[.!?])\s+", text)
    cues: list[str] = []
    for part in parts:
        words = part.split()
        while words:  # captions of at most ~12 words read comfortably at narration pace
            cues.append(" ".join(words[:12]))
            words = words[12:]
    return cues


def cmd_srt(args: argparse.Namespace, chapters: list[Chapter]) -> None:
    timing = chapter_lengths(args, chapters)
    lines: list[str] = []
    n = 0
    for c, (start, spoken) in zip(chapters, timing):
        cues = sentences(c.narration)
        total_words = sum(len(q.split()) for q in cues)
        at = start + LEAD_IN
        for q in cues:
            length = spoken * len(q.split()) / total_words
            n += 1
            lines += [str(n), f"{fmt(at, True)} --> {fmt(at + length, True)}", q, ""]
            at += length
    args.work.mkdir(parents=True, exist_ok=True)
    srt = args.work / "beta2-speedwalk.srt"
    srt.write_text("\n".join(lines), encoding="utf-8")
    chapters_txt = args.work / "youtube-chapters.txt"
    chapters_txt.write_text("".join(f"{fmt(s)} {c.title}\n" for c, (s, _) in zip(chapters, timing)),
                            encoding="utf-8")
    print(f"wrote {srt} ({n} cues) and {chapters_txt}")


def drawtext(title: str) -> str:
    safe = title.replace("\\", "\\\\").replace(":", "\\:").replace("'", "’")
    return (f"drawbox=x=0:y=ih-170:w=iw:h=110:color=black@0.55:t=fill:enable='lt(t,4)',"
            f"drawtext=fontfile='{FONT}':text='{safe}':x=96:y=h-148:fontsize=46:fontcolor=white:"
            f"alpha='if(lt(t,0.3),t/0.3,if(lt(t,3.6),1,max(0,(4-t)/0.4)))':enable='lt(t,4)'")


def cmd_mux(args: argparse.Namespace, chapters: list[Chapter]) -> None:
    for tool in ("ffmpeg", "ffprobe"):
        if shutil.which(tool) is None:
            raise SystemExit(f"{tool} is not on PATH; try `nix shell nixpkgs#ffmpeg`")
    voice = voice_id(args)
    segments = args.work / "segments"
    segments.mkdir(parents=True, exist_ok=True)
    listing = []
    for c in chapters:
        clip = args.clips / c.clip
        mp3 = cached_mp3(args.work, voice, c)
        for need in (clip, mp3):
            if not need.is_file():
                raise SystemExit(f"{c.id}: {need} is missing")
        length = max(probe_seconds(mp3) + LEAD_IN + TAIL, c.target if args.hold_target else 0.0)
        out = segments / f"{c.number:02d}-{c.id}.mp4"
        video = (f"[0:v]fps=30,scale=1920:1080:force_original_aspect_ratio=decrease,"
                 f"pad=1920:1080:(ow-iw)/2:(oh-ih)/2,setsar=1,"
                 f"tpad=stop_mode=clone:stop_duration={length:.3f},trim=duration={length:.3f}")
        if not args.no_titles:
            video += "," + drawtext(c.title)
        audio = (f"[1:a]aresample=48000,aformat=channel_layouts=stereo,"
                 f"adelay={int(LEAD_IN * 1000)}:all=1,apad,atrim=duration={length:.3f}")
        subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", str(clip), "-i", str(mp3),
                        "-filter_complex", f"{video}[v];{audio}[a]", "-map", "[v]", "-map", "[a]",
                        "-c:v", "libx264", "-preset", "slow", "-crf", "18", "-pix_fmt", "yuv420p",
                        "-c:a", "aac", "-b:a", "192k", str(out)], check=True)
        listing.append(f"file '{out.resolve()}'")
        print(f"rendered {out.name} ({length:.1f}s)")
    concat = args.work / "segments.txt"
    concat.write_text("\n".join(listing) + "\n", encoding="utf-8")
    joined = args.work / "joined.mp4"
    subprocess.run(["ffmpeg", "-y", "-v", "error", "-f", "concat", "-safe", "0", "-i", str(concat),
                    "-c", "copy", str(joined)], check=True)
    args.estimate = False
    cmd_srt(args, chapters)
    master = args.out
    subprocess.run(["ffmpeg", "-y", "-v", "error", "-i", str(joined),
                    "-i", str(args.work / "beta2-speedwalk.srt"),
                    "-map", "0:v", "-map", "0:a", "-map", "1:s", "-c:v", "copy",
                    "-af", "loudnorm=I=-14:TP=-1.5:LRA=11", "-c:a", "aac", "-b:a", "192k",
                    "-c:s", "mov_text", "-metadata:s:s:0", "language=eng",
                    "-movflags", "+faststart", str(master)], check=True)
    print(f"wrote {master}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", nargs="?", default="plan", choices=["plan", "tts", "srt", "mux"])
    parser.add_argument("--script", type=Path, default=DEFAULT_SCRIPT)
    parser.add_argument("--work", type=Path, default=DEFAULT_WORK, help="cache and intermediate folder")
    parser.add_argument("--clips", type=Path, default=DEFAULT_WORK / "clips",
                        help="folder with the 1920x1080 chapter clips named in the cues")
    parser.add_argument("--out", type=Path, default=DEFAULT_WORK / "sparksmith-beta2-speedwalk-1080p.mp4")
    parser.add_argument("--voice-id", help="ElevenLabs voice id (default: the config file)")
    parser.add_argument("--only", nargs="*", help="tts: synthesize only these chapter ids")
    parser.add_argument("--yes", action="store_true", help="tts: allow billed ElevenLabs requests")
    parser.add_argument("--estimate", action="store_true", help="srt: use script times, not MP3 lengths")
    parser.add_argument("--hold-target", action="store_true",
                        help="never cut a chapter shorter than its target length")
    parser.add_argument("--no-titles", action="store_true", help="mux: no lower-third chapter titles")
    args = parser.parse_args()
    chapters = parse_script(args.script)
    {"plan": cmd_plan, "tts": cmd_tts, "srt": cmd_srt, "mux": cmd_mux}[args.command](args, chapters)


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        sys.exit(f"{error.cmd[0]} failed with status {error.returncode}")
