---
status: accepted
---

# Device crates take plain values and never see the Machine profile

#87 splits `sans-core` into self-contained crates. Today the ODrive link builds its configuration from the whole Machine profile and revalidates the profile's ODrive section, and lift operations, Stop and the cameras take the profile in their constructors. We decided that no device crate imports the Machine profile. Each crate defines its own plain values, and one mapping module in `sans-core` builds them from the validated profile. #90 introduces the mapping with the ODrive link. #91 and #92 follow for the lift axis and the cameras.

Validation splits the same way. `config.rs` keeps every operator-facing rule, ceiling and message, so a bad profile reads as it does today and the `MAX_*` ceilings stay in one place. Each device crate's constructor checks only the structural rules its own code relies on, such as a serial that parses, finite ordered travel bounds and a positive finite scale, and returns its own typed error.

## Considered Options

- **A shared profile crate that every device crate imports.** Rejected: the constructors could stay as they are, but every device crate would depend on the whole profile schema. A change to a pickup or storage field would rebuild the ODrive link and could break it, and no device crate could be built in a test without a profile.
- **Move the validation rules into the device crates.** Rejected: profile problems are named by profile path and shown to the operator. The crates would have to report problems for the mapping module to translate back into paths, and the ceilings would leave `config.rs`.
- **Let the device crates trust their inputs.** Rejected: the link promises that no caller can make it write a move outside travel. That promise would then depend on whoever built its values.

## Consequences

- The mapping module copies fields from the profile into each crate's values. That copying is the price of the dependency rule.
- About five structural checks exist both in `config.rs` and in a device crate's constructor. `config.rs` produces the operator's message, and the constructor guards the crate.
- A profile schema change edits `config.rs`, the example template and the mapping module. A device crate changes only when it needs a new value.
- Device tests build plain values directly and need no profile file. Once the mapping module exists, tests in `sans-core` show that the valid fixture profile maps to values every device crate accepts. The first-start template is uncommissioned on purpose and is not part of that test.
- The link and the lift axis share one axis geometry value, defined by the link, so direction, travel bounds and unit conversion cannot drift apart.
