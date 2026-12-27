Import("env")
import os
import secrets
from pathlib import Path
header = os.environ.get("TAUTOG_PAIR_HEADER")
cfg = Path(header) if header else Path(env["PROJECT_DIR"]) / "src" / "pair.h"
if header and (not cfg.is_absolute() or not cfg.is_file()):
    raise ValueError("TAUTOG_PAIR_HEADER must be an absolute path to an existing file")
if not cfg.exists():
    with cfg.open('x', encoding='ascii') as f:
        f.write('#define LINK_SSID "S2Link-' + secrets.token_hex(4) + '"\n')
        f.write('#define LINK_KEY "' + secrets.token_hex(16) + '"\n')
env.Append(CPPDEFINES=[("TAUTOG_PAIR_HEADER", env.StringifyMacro(cfg.as_posix()))])
