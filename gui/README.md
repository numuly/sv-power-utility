# SV1 Power Utility — installations and how to run

Two programs, both **thin clients** that only talk to the executor's socket:

| | |
|---|---|
| `sv-panel` | the control panel: who is in control, temperatures, curve, manual speed, power limits |
| `sv-tray` | the tray icon: the same state and the four quick actions; `sv-tray --window` opens the panel when no tray host exists |

**Nothing here touches the EC directly.** `/proc/acpi/call` has exactly one serialized
accessor and a GUI poking that mailbox would be a second one; the panel and the tray speak
the typed socket protocol instead. The package temperature comes from sysfs (coretemp), the
same source the governor reads.

## Install

    install -m 0755 gui/sv-panel   /usr/local/bin/sv-panel
    install -m 0755 target/release/sv-tray /usr/local/bin/sv-tray
    install -m 0644 gui/sv-panel.desktop /usr/share/applications/
    install -m 0644 gui/sv-tray.desktop  /home/<you>/.config/autostart/

## Use

* Launch **SV1 Power Utility** from the application menu, or run `sv-tray` and click its
  icon (a left click opens the menu).
* `sv-panel --dump` prints exactly what the window shows and exits — useful over SSH, in
  scripts, and to check the state without a display.
* `sv-panel --socket PATH` and `sv-tray` both read the socket from the governor's own
  config, so they follow a takeover or a rename without being reconfigured.

## What the panel cannot tell you

The fan curve register (`0x79`) is **write-only** on this hardware: no read-back, no
tachometer. So "the curve is cool" is the executor's **claim** about what it wrote, not a
measurement — the panel labels it that way on purpose. The power limits `0xCA/0xCB` are
also write-only; their value is reported from the executor's own record of what it applied.
