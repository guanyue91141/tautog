Import("env")
import secrets
from pathlib import Path
cfg = Path(env["PROJECT_DIR"]) / "src" / "pair.h"
if not cfg.exists():
    with cfg.open('x', encoding='ascii') as f:
        f.write('#define LINK_SSID "S2Link-' + secrets.token_hex(4) + '"\n')
        f.write('#define LINK_KEY "' + secrets.token_hex(16) + '"\n')
