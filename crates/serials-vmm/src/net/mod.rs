//! Userspace networking for the VMM.
//!
//! This is deliberately **not** built on `vmnet`. `Slirp` terminates the
//! guest's Ethernet frames in-process and provides DHCP, DNS, ICMP and a
//! connecting TCP proxy. That keeps the VMM free of
//! `com.apple.vm.networking`: only `com.apple.security.hypervisor` is needed.

pub mod slirp;
