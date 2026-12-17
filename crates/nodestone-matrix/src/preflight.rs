// Copyright (c) Nodestone contributors
// SPDX-License-Identifier: Apache-2.0

//! Reachability preflight for the hosts a cell is about to contact.
//!
//! A matrix row only says a cell failed; it cannot say whether the host was
//! unreachable, whether the connection was refused, or whether the name
//! resolved to an address family this machine cannot route. The preflight
//! answers exactly that, once per cell, before any payload is requested:
//! resolve every host the filter selects, then TCP-connect to each address in
//! the order a resolver returns them.
//!
//! The order matters as much as the results. A client that dials the first
//! address only — which is what a URL seed does — inherits the resolver's
//! preference, so a host whose AAAA record sorts first is unusable on a
//! network without working IPv6 even though the A record is fine.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use crate::diag::Diag;
use crate::source::SourceFilter;

/// How long one address gets to accept a TCP connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Probes every host `filter` would use for `corpus` and narrates the result.
///
/// Prints one `[preflight] host` line per address, in resolver order, plus a
/// verdict line naming the first address family that failed. Does nothing at
/// verbosity 0, so a quiet run pays a single branch.
pub fn probe(corpus: &crate::corpus::Corpus, filter: SourceFilter, diag: &Diag) {
    if !diag.wants(1) {
        return;
    }

    let hosts = hosts_for(corpus, filter);
    if hosts.is_empty() {
        diag.note(1, "preflight", "no host selected by this filter");
        return;
    }

    for host in &hosts {
        probe_host(host, diag);
    }
}

/// The distinct hosts a filter selects, in stable order.
fn hosts_for(corpus: &crate::corpus::Corpus, filter: SourceFilter) -> BTreeSet<String> {
    let mut hosts = BTreeSet::new();
    for file in &corpus.files {
        for url in corpus.sources.urls_for(&file.rel_path, filter) {
            if let Some(host) = host_of(&url) {
                hosts.insert(host);
            }
        }
    }
    hosts
}

/// `host[:port]` of an `http(s)://` URL, without the scheme.
fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    Some(authority.to_string())
}

/// Resolves `host` and connects to every address it names.
fn probe_host(host: &str, diag: &Diag) {
    let port = if host.ends_with(":80") { 80 } else { 443 };
    let target = if host.contains(':') && !host.starts_with('[') {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };

    let addresses: Vec<SocketAddr> = match target.to_socket_addrs() {
        Ok(addrs) => addrs.collect(),
        Err(error) => {
            diag.note(
                1,
                "preflight",
                format_args!("{host}: cannot resolve: {error}"),
            );
            return;
        }
    };
    if addresses.is_empty() {
        diag.note(1, "preflight", format_args!("{host}: resolved to nothing"));
        return;
    }

    let mut first_failure: Option<(IpAddr, String)> = None;
    let mut usable = 0usize;
    for address in &addresses {
        let started = Instant::now();
        match TcpStream::connect_timeout(address, CONNECT_TIMEOUT) {
            Ok(_) => {
                usable += 1;
                diag.note(
                    1,
                    "preflight",
                    format_args!(
                        "{host} -> {} ok in {:.0} ms",
                        address.ip(),
                        started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
            }
            Err(error) => {
                diag.note(
                    1,
                    "preflight",
                    format_args!(
                        "{host} -> {} FAILED after {:.0} ms: {error}",
                        address.ip(),
                        started.elapsed().as_secs_f64() * 1000.0
                    ),
                );
                if first_failure.is_none() {
                    first_failure = Some((address.ip(), error.to_string()));
                }
            }
        }
    }

    // The verdict a reader needs is about order, not counts: a client that only
    // dials the first address dies on the first line whenever that line failed.
    match (first_failure, &addresses.first()) {
        (Some((failed_ip, reason)), Some(first)) if first.ip() == failed_ip => diag.note(
            1,
            "preflight",
            format_args!(
                "{host}: FIRST resolved address {failed_ip} is unusable ({reason}); \
                 {usable}/{} addresses reachable — a single-address client fails here",
                addresses.len()
            ),
        ),
        (Some(_), _) => diag.note(
            1,
            "preflight",
            format_args!("{host}: {usable}/{} addresses reachable", addresses.len()),
        ),
        (None, _) => diag.note(
            1,
            "preflight",
            format_args!("{host}: all {} addresses reachable", addresses.len()),
        ),
    }
}
