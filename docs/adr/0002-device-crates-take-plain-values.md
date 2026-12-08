---
status: accepted
---

# Device crates take plain values and never see the Machine profile

#87 splits `sans-core` into self-contained crates. Today the ODrive link builds its configuration from the whole Machine profile and revalidates the profile's ODrive section, and lift operations, Stop and the cameras take the profile in their constructors. We decided that no device crate imports the Machine profile. Each crate defines its own plain values, and one mapping module in `sans-core` builds them from the validated profile. #90 introduces the mapping with the ODrive link. #91 and #92 follow for the lift axis and the cameras.

We split validation the same way. `config.rs` keeps every operator-facing rule, ceiling and message, so a bad profile produces the same messages as today and the `MAX_*` ceilings stay in one file. Each device crate's constructor checks only the structural rules its own code relies on and returns its own typed error. For the ODrive link those rules are a serial that parses, an axis of 0 or 1, non-zero durations, a positive finite scale and finite ordered travel bounds.

## Considered Options

We rejected three alternatives.

- **A shared profile crate that every device crate imports.** The constructors could stay as they are, but every device crate would depend on the whole profile schema. A change to a pickup or storage field would rebuild the ODrive link and could break it. A test could not construct a device without a profile.
- **Move the validation rules into the device crates.** `config.rs` names each problem by its profile path, and the application shows that message to the operator. The crates would have to report problems for the mapping module to translate back into paths, and the ceilings would leave `config.rs`.
- **Let the device crates trust their inputs.** The link promises that no caller can make it write a move outside travel. It could keep that promise only if every caller built valid values.

## Consequences

- The mapping module copies fields from the profile into each crate's values. The dependency rule requires that copying.
- About five structural checks exist both in `config.rs` and in a device crate's constructor. `config.rs` produces the operator's message. The constructor rejects invalid values from any other caller.
- A profile schema change edits `config.rs`, the example template and the mapping module. A device crate changes only when it needs a new value.
- Device tests build plain values directly and need no profile file. Once the mapping module exists, tests in `sans-core` show that the valid fixture profile maps to values every device crate accepts. The first-start template is uncommissioned on purpose and is not part of that test.
- The link defines one axis geometry value and the lift axis reuses it, so both use the same direction, travel bounds and unit conversion.
