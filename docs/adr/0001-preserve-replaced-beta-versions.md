# Preserve replaced beta files

## Context

An expected file on beta can be the last surviving copy of its version. Unlinking the aside after replacement would violate I1.

## Decision

After replacement, retain the aside in trash if it matches the expected version. Retain unexpected versions in conflicts. Protect the aside throughout crash recovery until its disposition is durable.

## Consequences

Ordinary replacements consume trash capacity and follow the configured retention policy. Conflicts require explicit cleanup.

## Alternatives

Discarding expected versions would lose recovery history. Keeping every version as a conflict would disable automatic retention for ordinary updates.
