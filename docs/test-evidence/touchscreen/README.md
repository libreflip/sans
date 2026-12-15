# Portrait touchscreen

These 600×952 renders show the native egui application with scripted devices. The camera fixtures use colored edge markers and a noise pattern to reveal clipping and resampling. The Stop fixture has no Monospace connection.

| Home consent | Page width |
| --- | --- |
| ![Home consent](headless-fixture-T1-home-required.png) | ![Page width entry](headless-fixture-T1-page-width.png) |
| **Scan session** | **Unconfirmed Stop** |
| ![Scan session with camera selectors](headless-fixture-T1-scanning.png) | ![Unconfirmed Stop](headless-fixture-T1-unconfirmed-stop.png) |

To regenerate on a host with a wgpu adapter, run `SANS_REQUIRE_PIXEL_PROOF=1 SANS_SCREENSHOT_DIR=/tmp/sans-renders cargo test -p sans --locked --test screenshots`. The test writes these four images and additional fixture views. Physical touchscreen and hardware checks require a supervised session.
