import sys, json, hashlib, os
sys.path.insert(0, '/home/user/workspace/popcap-extract/src')
from popcap_extract.installer import PopCapInstaller, InstallerKind
from popcap_extract import stage2
from popcap_extract.errors import InstallerFormatError
for p in sys.argv[1:]:
    name = os.path.basename(p)
    try:
        inst = PopCapInstaller(p); lay = inst.layout
        files = {}
        skip = {lay.game_exe.lower()}
        if lay.stage2_name: skip.add(lay.stage2_name.lower())
        for rel, e in lay.files.items():
            if rel.lower() not in skip: files[rel] = hashlib.sha256(e.data).hexdigest()
        if lay.kind is InstallerKind.TWO_STAGE:
            exe = stage2.decode(lay.stage2_dat.data).executable
        else:
            exe = lay.launcher.data if lay.launcher else b''
        files[lay.game_exe] = hashlib.sha256(exe).hexdigest()
        print(json.dumps({"installer": name, "kind": lay.kind.value, "game_dir": lay.game_dir, "game_exe": lay.game_exe,
                          "exe_sha256": hashlib.sha256(exe).hexdigest(), "files": files}), flush=True)
    except InstallerFormatError as e:
        print(json.dumps({"installer": name, "kind": "unsupported", "error": str(e)}), flush=True)
    except Exception as e:
        print(json.dumps({"installer": name, "kind": "error", "error": repr(e)}), flush=True)
