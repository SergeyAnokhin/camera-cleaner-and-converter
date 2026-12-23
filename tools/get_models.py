"""Prepares the two detectors of camclean in the folder `models/`.

    pip install ultralytics onnx
    python tools/get_models.py

yolov8s.onnx       people, cats, dogs, birds (Ultralytics, AGPL-3.0)
megadetector.onnx  animals on camera traps (MegaDetector v1000 "sorrel", same licence family)

The weights are downloaded from the authors' GitHub releases and converted to ONNX on this PC;
they are not part of this repository. Files that are already there are left alone.
"""
import shutil
import sys
import tempfile
import urllib.request
from pathlib import Path

MODELS = {
    "yolov8s.onnx": "https://github.com/ultralytics/assets/releases/download/v8.3.0/yolov8s.pt",
    "megadetector.onnx": "https://github.com/agentmorris/MegaDetector/releases/download/v1000.0/md_v1000.0.0-sorrel.pt",
}


def main() -> int:
    out = Path(__file__).resolve().parent.parent / "models"
    out.mkdir(exist_ok=True)
    todo = {n: u for n, u in MODELS.items() if not (out / n).exists()}
    if not todo:
        print("Both models are already in", out)
        return 0
    try:
        from ultralytics import YOLO
    except ImportError:
        print("First: pip install ultralytics onnx")
        return 1
    with tempfile.TemporaryDirectory() as tmp:
        for name, url in todo.items():
            print("Downloading", url)
            pt = Path(tmp) / Path(url).name
            urllib.request.urlretrieve(url, pt)
            onnx = YOLO(str(pt)).export(format="onnx", imgsz=640, opset=12, simplify=False)
            shutil.move(onnx, out / name)
            print("Ready:", out / name)
    return 0


if __name__ == "__main__":
    sys.exit(main())
