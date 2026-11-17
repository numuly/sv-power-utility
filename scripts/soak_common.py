#!/usr/bin/env python3
"""soak_common.py -- the ONE claim vocabulary shared by the soak tools (TASKS r118 T196).

`soak-verdict.py` and `soak-drive.py` both accept the executor's claims, and they used to
disagree: verdict rejected a bare `auto`, drive accepted it. A bare `auto` is the executor's
legal startup / partial-write claim (`sv-hw` server), i.e. `Observed::Unknown` -- not a
continuous-fan duty and not a curve. Keeping the list in one module means the two tools cannot
drift again.

The installed copies live side by side in `/usr/local/bin` (`sv-soak-*` plus `soak_common.py`),
so the importing script only has to put its own directory on `sys.path`.
"""
from __future__ import annotations

#: The executor's "nothing claimed yet" value: legal, but not judgeable.
CLAIM_AUTO = "auto"
#: A claim that names a state: `auto:<curve>` (EC two-state curve) or `override:<duty>`.
CLAIM_PREFIXES = ("auto:", "override:")


def claim_in_vocabulary(claim: str) -> bool:
    """Whether a claim string is something the executor can legitimately report."""
    return claim == CLAIM_AUTO or claim.startswith(CLAIM_PREFIXES)
