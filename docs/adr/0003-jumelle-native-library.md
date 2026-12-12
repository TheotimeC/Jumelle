# Expose Jumelle as a native Rust library

## Context

An embedding application needs to synchronize the same Windows and WSL directories through several transports.

## Decision

Expose a public Rust crate named `jumelle` under the MIT license. Keep the Windows directory, distribution, Linux directory and trusted peer executable in a folder-pair configuration. Select the transport on each call. The native peer and reconciliation semantics are shared by both transports.

## Consequences

The Rust API is a product interface. Windows starts the Linux peer once per sync call. With TCP, the process pipes bootstrap a random key and port, then file data travels over an authenticated loopback connection. Existing prototype crates retain their internal names.

## Alternatives

An external Unison installation would supply an existing synchronization engine on each platform. A native engine gives Jumelle control of scanning, batching, conflict handling and the wire protocol. Relative performance requires measurements.
