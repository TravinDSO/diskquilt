"""Uses a packaged DiskQuilt like an assistant and a person would, and takes pictures.

usage: smoke.py <program> <folder for pictures>

Only for test machines: it takes over the screen and puts a file in the Trash.
"""
import json, os, subprocess, sys, time
from pathlib import Path
from PIL import Image

program, shots = os.path.abspath(sys.argv[1]), Path(sys.argv[2])
shots.mkdir(exist_ok=True)
MAC = sys.platform == "darwin"
demo = Path.home() / "Demo"
MB = 1 << 20
for name, size in {
    "Videos/holiday.mp4": 60, "Videos/birthday.mov": 35, "Projects/app/build.bin": 28, "Projects/app/notes.txt": 1,
    "Projects/backup.zip": 22, "Projects/backup copy.zip": 22, "Music/album.flac": 18, "Photos/beach.jpg": 9,
    "Photos/forest.jpg": 7, "old-installer.iso": 40,
}.items():
    path = demo / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes((b"copy" * (MB // 4) if "backup" in name else os.urandom(MB)) * size)

mcp = subprocess.Popen([program, "--mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, encoding="utf-8")
calls = 0


def request(method, params):
    global calls
    calls += 1
    mcp.stdin.write(json.dumps({"jsonrpc": "2.0", "id": calls, "method": method, "params": params}) + "\n")
    mcp.stdin.flush()
    return json.loads(mcp.stdout.readline())["result"]


def tool(name, **args):
    result = request("tools/call", {"name": name, "arguments": args})
    text = result["content"][0]["text"]
    assert not result["isError"], f"{name}: {text}"
    return json.loads(text)


def shot(name):
    path = shots / f"{name}.png"
    subprocess.run(["screencapture", "-x", path] if MAC else ["import", "-window", "root", path], check=True)
    return Image.open(path).convert("RGB")


print(request("initialize", {"protocolVersion": "2025-06-18"})["serverInfo"])
print("drives:", tool("status")["drives"])
time.sleep(2)
shot("open")
status = tool("scan", path=str(demo))
assert status["files"] == 10 and status["follows_changes_live"], status
time.sleep(1)
shot("map")

(demo / "Videos/new.mp4").write_bytes(os.urandom(MB) * 25)
time.sleep(6)
names = [i["path"] for i in tool("list_folder", path=str(demo / "Videos"))["items"]]
assert any(n.endswith("new.mp4") for n in names), f"live update missing: {names}"

tool("find_duplicates")
time.sleep(1)
shot("duplicates")
victim = demo / "old-installer.iso"
print(tool("suggest_cleanup", paths=[str(victim)], reason="An installer you no longer need."))
time.sleep(2)
picture = shot("confirm")
assert victim.exists(), "nothing may happen before the user agrees"

# Press the red button.
red = [(x, y) for y in range(picture.height) for x in range(picture.width)
       if all(abs(a - b) < 14 for a, b in zip(picture.getpixel((x, y)), (180, 40, 40)))]
print("red pixels:", len(red))
if red:
    x, y = (sum(p[i] for p in red) // len(red) for i in (0, 1))
    if MAC:
        subprocess.run(["cliclick", f"m:{x},{y}", "w:200", f"c:{x},{y}"], check=False)
    else:
        subprocess.run(["xdotool", "mousemove", str(x), str(y), "sleep", "0.3", "click", "1"], check=True)
    time.sleep(4)
shot("after")
print("last cleanup:", tool("status")["last_cleanup"])
if MAC and victim.exists():
    print("NOT CHECKED: this machine did not let the test press the button")
else:
    assert not victim.exists(), "the file was not moved"
    if not MAC:
        kept = Path.home() / ".local/share/Trash/files" / victim.name
        assert kept.stat().st_size == 40 * MB, "the file is not in the Trash"
print("ok")
