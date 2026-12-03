# Self-calibrating pickup thresholds, with Home at every Machine preparation

Pickup classification used commissioned millibar thresholds (`vacuum_working_drop_mbar`, `pickup_drop_mbar`). Those values depend on the pump, the hoses, the suction box's sealing and ambient pressure. Each sealing improvement already made the commissioned numbers stale. So the machine now measures its own levels instead.

Vacuum calibration, part of Machine preparation at startup, measures the Unsealed drop and the vacuum-on noise σ. Each Capture attempt measures its own Sealed drop during a dwell in the Touchdown hold. The thresholds are derived from those measurements:

- **Pickup:** Unsealed drop + 5σ.
- **Seal lost:** halfway between the Unsealed drop and the Sealed drop.
- **Vacuum working:** half the Unsealed drop.

Calibration fails when the Unsealed drop is below 10σ. The per-attempt vacuum-off Pressure baseline stays, so the calibrated drops survive changes in ambient pressure.

The Unsealed drop is only valid if nothing is touching the suction box. So Machine preparation always runs Home before calibrating, even when the ODrive already reports a valid homed reference. That deliberately departs from letting native homed evidence skip Home at startup. Native evidence still keeps Position trust across Stop, Clear Stop and New Book.

## Considered Options

- **Keep the commissioned mbar thresholds.** Rejected: they need re-commissioning after any pneumatic change, and nothing alerts anyone when they go stale.
- **Move to the Home position without homing when native evidence exists.** Rejected: once the box moves anyway, homing costs little more and gives the same clear position from a known reference.
- **Take the Sealed drop once per Scan session.** Rejected: paper porosity and page size vary from page to page, so a per-attempt reference adapts to them.

## Consequences

The multipliers (5σ, 50%, ½ and 10σ) and the calibration timings are code constants, not Machine-profile values, until labelled hardware data justifies tuning them per machine. `never_sealed` is decided during the Touchdown hold, before any lift.
