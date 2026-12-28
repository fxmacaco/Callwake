#!/usr/bin/env python3
"""Renders the comparison video of the README from `index.html` and the numbers in `data.json`.

  pip install playwright imageio-ffmpeg
  python bench/video/render.py [--browser <chrome or chromium>] [--at 3.5,12 --out <dir>]

Writes `site/media/callwake-comparison.gif` and `.mp4`. `--at` only saves single frames.
"""

import argparse
import json
import subprocess
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

from playwright.sync_api import sync_playwright

HERE = Path(__file__).resolve().parent
MEDIA = HERE.parents[1] / "site" / "media"
# A GIF counts in hundredths of a second, so 25 frames per second are exact.
FPS, GIF_FPS, WORKERS = 50, 25, 4


def capture(browser_path, moments, out):
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(executable_path=browser_path)
        page = browser.new_page(viewport={"width": 960, "height": 540}, device_scale_factor=2)
        page.goto((HERE / "index.html").as_uri())
        page.evaluate("data => setup(data)", json.loads((HERE / "data.json").read_text(encoding="utf-8")))
        page.evaluate("render(0)")
        page.evaluate("Promise.all([...document.fonts].map(font => font.load()))")
        for name, moment in moments:
            page.evaluate(f"render({moment})")
            page.screenshot(path=str(Path(out) / f"{name}.png"))
        duration = page.evaluate("DURATION")
        browser.close()
    return duration


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--browser")
    parser.add_argument("--at")
    parser.add_argument("--out", default=".")
    args = parser.parse_args()
    if args.at:
        capture(args.browser, [(f"at-{float(at):05.2f}", float(at)) for at in args.at.split(",")], args.out)
        return

    from imageio_ffmpeg import get_ffmpeg_exe

    MEDIA.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="callwake-video-") as frames:
        duration = capture(args.browser, [], frames)
        moments = [(f"{i:05}", i / FPS) for i in range(round(duration * FPS))]
        with ProcessPoolExecutor(WORKERS) as pool:
            parts = [pool.submit(capture, args.browser, moments[i::WORKERS], frames) for i in range(WORKERS)]
            for part in parts:
                part.result()
        source = [get_ffmpeg_exe(), "-y", "-loglevel", "error", "-framerate", str(FPS), "-i", str(Path(frames) / "%05d.png")]
        mp4 = ["-c:v", "libx264", "-preset", "slow", "-crf", "18", "-pix_fmt", "yuv420p", "-movflags", "+faststart"]
        subprocess.run([*source, *mp4, str(MEDIA / "callwake-comparison.mp4")], check=True)
        gif = (
            f"fps={GIF_FPS},scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=64:stats_mode=full[p];"
            "[b][p]paletteuse=dither=none:diff_mode=rectangle"
        )
        subprocess.run([*source, "-vf", gif, str(MEDIA / "callwake-comparison.gif")], check=True)
    for file in sorted(MEDIA.glob("callwake-comparison.*")):
        print(f"{file.name}: {file.stat().st_size:,} bytes, {duration} s")


if __name__ == "__main__":
    main()
