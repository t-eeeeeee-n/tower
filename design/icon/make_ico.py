"""src-tauri/icons/icon.ico を tower-icon.svg と tower-icon-small.svg から作る。

使い方: python design/icon/make_ico.py <logo-design スキルの scripts フォルダ> src-tauri/icons/icon.ico

48px までは線を太くした tower-icon-small.svg を使う。画面の拡大率 150% のタスクバーは 40px の画像を使い、
通常の形では線が細く見えたため。
"""
import os
import sys
import tempfile

sys.path.insert(0, sys.argv[1])
import render_png  # noqa: E402

here = os.path.dirname(os.path.abspath(__file__))
plan = [("tower-icon-small.svg", s) for s in (16, 20, 24, 32, 40, 48)] + [("tower-icon.svg", s) for s in (64, 256)]
with tempfile.TemporaryDirectory() as tmp:
    files = []
    for svg, size in plan:
        out = os.path.join(tmp, f"{size}.png")
        render_png.render(os.path.join(here, svg), out, size, size)
        files.append(out)
    render_png.write_ico(files, sys.argv[2])
