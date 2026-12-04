#!/usr/bin/env python3
"""Run eight pinned ET SIP observations against synthetic offline Suricata captures."""

import argparse
from dataclasses import asdict, dataclass
from datetime import datetime, timedelta, timezone
from hashlib import md5, sha256
from ipaddress import IPv4Address
import json
from pathlib import Path
import re
import struct
import subprocess

FEED_SHA256 = "b711f89737a56fafdf4e70dd03345bf9b9e0ace84728e8ce8f1fc2d2776b138d"
ENGINE_VERSION = "8.0.8"
REVISIONS = {
    2003192: 4,
    2009698: 1,
    2003193: 5,
    2009699: 1,
    2003194: 6,
    2009700: 1,
    2012296: 2,
    2011422: 2,
}
HOME = "198.51.100.10"
CLIENTS = ("192.0.2.10", "192.0.2.11")
EPOCH = 1_760_000_000
SECONDS = 1_000_000
STEP = 10_000
CONFIG = """%YAML 1.1
---
vars:
  address-groups:
    HOME_NET: "[198.51.100.10]"
    EXTERNAL_NET: "!$HOME_NET"
stream:
  midstream: false
unix-command:
  enabled: no
outputs:
  - eve-log:
      enabled: yes
      filetype: regular
      filename: eve.json
      types:
        - alert
"""


@dataclass(frozen=True)
class Alert:
    sid: int
    revision: int
    time_us: int
    transport: str
    source: str
    destination: str
    packet: int
    packet_source: str
    packet_kind: str
    direction: str
    source_port: int
    destination_port: int


def digest(data: bytes) -> str:
    return sha256(data).hexdigest()


def checksum(data: bytes) -> int:
    padded = data + b"\0" * (len(data) % 2)
    value = sum(struct.unpack(f"!{len(padded) // 2}H", padded))
    while value >> 16:
        value = (value & 0xFFFF) + (value >> 16)
    return 0xFFFF ^ value


class Capture:
    def __init__(self, transport: str):
        self.transport = transport
        self.packets: list[tuple[int, bytes, bool]] = []
        self.sip_payloads: list[str] = []
        self.registrations_completed = 0

    def packet(self, time_us, origin, peer, payload="", seq=0, ack=0, flags=0):
        body = payload.encode("ascii")
        if body:
            self.sip_payloads.append(payload)
        source, source_port = origin
        destination, destination_port = peer
        addresses = IPv4Address(source).packed + IPv4Address(destination).packed
        if self.transport == "TCP":
            protocol = 6
            check_offset = 16
            segment = struct.pack(
                "!HHIIBBHHH",
                source_port,
                destination_port,
                seq,
                ack,
                0x50,
                flags,
                65535,
                0,
                0,
            )
        else:
            protocol = 17
            check_offset = 6
            segment = struct.pack(
                "!HHHH", source_port, destination_port, 8 + len(body), 0
            )
        segment += body
        pseudo = addresses + struct.pack("!BBH", 0, protocol, len(segment))
        transport_check = checksum(pseudo + segment) or 0xFFFF
        segment = (
            segment[:check_offset]
            + struct.pack("!H", transport_check)
            + segment[check_offset + 2 :]
        )
        header = (
            struct.pack(
                "!BBHHHBBH",
                0x45,
                0,
                20 + len(segment),
                len(self.packets),
                0,
                64,
                protocol,
                0,
            )
            + addresses
        )
        header = header[:10] + struct.pack("!H", checksum(header)) + header[12:]
        ethernet = bytes.fromhex("0200000000020200000000010800")
        self.packets.append((time_us, ethernet + header + segment, bool(body)))

    def call(
        self, time_us, ordinal, method, *, reverse=False, user_agent=None, marker=None
    ):
        client = (CLIENTS[0], 20_000 + ordinal)
        server = (HOME, 5060)
        if reverse:
            client, server = server, client
        self.exchange(
            time_us,
            client,
            server,
            (
                request(
                    method,
                    self.transport,
                    client,
                    ordinal,
                    user_agent=user_agent,
                    marker=marker,
                ),
            ),
        )

    def registration(self, time_us, ordinal, *, reverse=False):
        client = (CLIENTS[ordinal % 2], 20_000 + ordinal)
        server = (HOME, 5060)
        if reverse:
            client, server = server, client
        challenge = 'Digest realm="fixture.invalid", nonce="fixture-nonce"'
        target = "sip:fixture.invalid"

        def hash_md5(text):
            return md5(text.encode("ascii"), usedforsecurity=False).hexdigest()

        response_hash = hash_md5(
            f"{hash_md5('fixture:fixture.invalid:fixture-secret')}:"
            f"fixture-nonce:{hash_md5(f'REGISTER:{target}')}"
        )
        authorization = (
            f'Digest username="fixture", realm="fixture.invalid", nonce="fixture-nonce", '
            f'uri="{target}", response="{response_hash}", algorithm=MD5'
        )
        initial = request("REGISTER", self.transport, client, ordinal)
        challenge = response(
            401, "Unauthorized", initial, extra=f"WWW-Authenticate: {challenge}"
        )
        authorized = request(
            "REGISTER",
            self.transport,
            client,
            ordinal,
            cseq=2,
            authorization=authorization,
        )
        ok = response(
            200,
            "OK",
            authorized,
            extra=f"Contact: <sip:fixture@{client[0]}>;expires=300",
        )
        self.exchange(
            time_us - 100, client, server, (initial, challenge, authorized, ok)
        )
        self.registrations_completed += 1

    def exchange(self, time_us, client, server, messages):
        origin, peer = client, server
        if self.transport == "TCP":
            self.packet(time_us - 3, client, server, seq=1000, flags=0x02)
            self.packet(time_us - 2, server, client, seq=2000, ack=1001, flags=0x12)
            self.packet(time_us - 1, client, server, seq=1001, ack=2001, flags=0x10)
            seq, ack = 1001, 2001
            for payload in messages:
                self.packet(time_us, origin, peer, payload, seq, ack, 0x18)
                time_us += 100
                origin, peer = peer, origin
                seq, ack = ack, seq + len(payload)
            self.packet(time_us, origin, peer, seq=seq, ack=ack, flags=0x11)
            self.packet(time_us + 1, peer, origin, seq=ack, ack=seq + 1, flags=0x11)
            self.packet(time_us + 2, origin, peer, seq=seq + 1, ack=ack + 1, flags=0x10)
        else:
            for payload in messages:
                self.packet(time_us, origin, peer, payload)
                time_us += 100
                origin, peer = peer, origin

    def write(self, target: Path):
        with target.open("wb") as output:
            output.write(struct.pack("<IHHIIII", 0xA1B2C3D4, 2, 4, 0, 0, 65535, 1))
            for time_us, packet, _ in self.packets:
                seconds, micros = divmod(time_us, SECONDS)
                output.write(
                    struct.pack(
                        "<IIII", EPOCH + seconds, micros, len(packet), len(packet)
                    )
                )
                output.write(packet)


def request(
    method,
    transport,
    client,
    ordinal,
    *,
    cseq=1,
    authorization=None,
    user_agent=None,
    marker=None,
):
    branch = f"z9hG4bK-fixture-{ordinal}-{cseq}"
    lines = [
        f"{method} sip:fixture.invalid SIP/2.0",
        f"Via: SIP/2.0/{transport} {client[0]}:{client[1]};branch={branch}",
        "Max-Forwards: 70",
        "From: <sip:fixture@fixture.invalid>;tag=offline-fixture",
        "To: <sip:fixture@fixture.invalid>",
        f"Call-ID: offline-{ordinal}@fixture.invalid",
        f"CSeq: {cseq} {method}",
        f"Contact: <sip:fixture@{client[0]}>",
    ]
    if authorization:
        lines.append(f"Authorization: {authorization}")
    if user_agent:
        lines.append(f"User-Agent: {user_agent}")
    if marker:
        lines.append(f"X-Fixture-Test: {marker}")
    return "\r\n".join(lines + ["Content-Length: 0", "", ""])


def response(status, reason, request_text, *, extra):
    headers = [
        f"{header};tag=offline-server" if header.startswith("To:") else header
        for header in request_text.split("\r\n")
        if header.startswith(("Via:", "From:", "To:", "Call-ID:", "CSeq:"))
    ]
    return "\r\n".join(
        [f"SIP/2.0 {status} {reason}", *headers, extra, "Content-Length: 0", "", ""]
    )


def selected_signatures(feed: Path):
    raw = feed.read_bytes()
    if digest(raw) != FEED_SHA256:
        raise ValueError("upstream feed SHA-256 mismatch")
    selected = {}
    for line in raw.splitlines():
        sid = re.search(rb"\bsid:(\d+);", line)
        if line.startswith(b"alert ") and sid and int(sid[1]) in REVISIONS:
            number = int(sid[1])
            revision = re.search(rb"\brev:(\d+);", line)
            if (
                number in selected
                or not revision
                or int(revision[1]) != REVISIONS[number]
            ):
                raise ValueError(f"duplicate or unexpected rule revision for {number}")
            selected[number] = line
    if set(selected) != set(REVISIONS):
        raise ValueError("selected source SID set changed")
    scanner_literals = re.findall(rb'\bcontent:"([^"]+)";', selected[2011422])
    if len(scanner_literals) != 2:
        raise ValueError("expected a single secondary literal for the offline control")
    marker = re.sub(
        rb"\|([0-9a-fA-F ]+)\|",
        lambda match: bytes.fromhex(match[1].decode("ascii")),
        scanner_literals[-1],
    )
    if not marker or not all(32 <= byte < 127 for byte in marker):
        raise ValueError("expected an inert printable marker for the offline control")
    return selected, marker.decode("ascii")


def expected_alert(
    sid,
    time_us,
    transport,
    *,
    outbound=False,
    ordinal=0,
    packet=1,
    packet_kind="sip_payload",
):
    source = (HOME, 5060) if outbound else (CLIENTS[0], 20_000 + ordinal)
    destination = (CLIENTS[ordinal % 2], 20_000 + ordinal) if outbound else (HOME, 5060)
    return Alert(
        sid,
        REVISIONS[sid],
        time_us,
        transport,
        source[0],
        destination[0],
        packet,
        "wire/pcap",
        packet_kind,
        "to_client" if outbound else "to_server",
        source[1],
        destination[1],
    )


def volume_cases(raw_tcp: bool):
    for family, by_transport, count, window in (
        ("invite", {"TCP": 2003192, "UDP": 2009698}, 100, 60),
        ("register", {"TCP": 2003193, "UDP": 2009699}, 100, 60),
        ("challenge", {"TCP": 2003194, "UDP": 2009700}, 5, 360),
    ):
        for transport in by_transport:
            if not raw_tcp and transport == "UDP":
                continue
            boundaries = ["below", "at", "above", "reset", "reversed", "opposite"]
            if raw_tcp and transport == "TCP":
                boundaries.append("nominal_sip_below")
            for boundary in boundaries:
                actual_transport = transport
                if boundary == "opposite":
                    actual_transport = "UDP" if transport == "TCP" else "TCP"
                actual_sid = by_transport[actual_transport]
                capture = Capture(actual_transport)
                outbound = family == "challenge"
                tcp = actual_transport == "TCP"
                # Raw TCP detection inspects both the original payload and the reassembled
                # stream in these complete synthetic flows. TCP control frames can release
                # buffered bytes without carrying an additional decoded SIP message.
                inspections = 2 if tcp and raw_tcp else 1
                trigger_offer = (count + inspections - 1) // inspections
                amount = trigger_offer + {"below": -1, "above": 1}.get(boundary, 0)
                if boundary == "nominal_sip_below":
                    amount = count - 1
                starts = (
                    [SECONDS, (window + 2) * SECONDS]
                    if boundary == "reset"
                    else [SECONDS]
                )
                alerts = []
                for wave, start in enumerate(starts):
                    for offset in range(amount):
                        time_us = start + offset * STEP
                        ordinal = wave * amount + offset
                        if outbound:
                            capture.registration(
                                time_us, ordinal, reverse=boundary == "reversed"
                            )
                        else:
                            capture.call(
                                time_us,
                                ordinal,
                                family.upper(),
                                reverse=boundary == "reversed",
                            )
                        if offset != trigger_offer - 1 or boundary == "reversed":
                            continue
                        if tcp and outbound:
                            packet = ordinal * 10 + 5
                        elif tcp and raw_tcp:
                            time_us += 101
                            packet = ordinal * 7 + 6
                        elif tcp:
                            packet = ordinal * 7 + 4
                        elif outbound:
                            packet = ordinal * 4 + 2
                        else:
                            packet = ordinal + 1
                        alerts.append(
                            expected_alert(
                                actual_sid,
                                time_us,
                                actual_transport,
                                outbound=outbound,
                                ordinal=ordinal,
                                packet=packet,
                                packet_kind=(
                                    "tcp_control"
                                    if tcp and raw_tcp and not outbound
                                    else "sip_payload"
                                ),
                            )
                        )
                profile = "" if raw_tcp else "_packet_only"
                yield f"{family}_{transport.lower()}{profile}_{boundary}", capture, alerts


def scanner_cases(marker):
    for name, user_agent, content, sid in (
        ("legitimate_asterisk", "Asterisk PBX", None, 2012296),
        ("legitimate_asterisk_lowercase", "asterisk pbx", None, 2012296),
        ("asterisk_near_miss", "Asterisk", None, None),
        ("ordinary_options", "ExampleDeskPhone/2.0", None, None),
        ("options_inert_literal", "ExampleDeskPhone/2.0", marker, 2011422),
        ("options_inert_near_miss", "ExampleDeskPhone/2.0", marker[:-1], None),
    ):
        capture = Capture("UDP")
        capture.call(SECONDS, 0, "OPTIONS", user_agent=user_agent, marker=content)
        alerts = [] if sid is None else [expected_alert(sid, SECONDS, "UDP")]
        yield name, capture, alerts
    capture = Capture("UDP")
    for ordinal, time_us in enumerate((SECONDS, SECONDS + STEP, 62 * SECONDS)):
        capture.call(time_us, ordinal, "OPTIONS", user_agent="Asterisk PBX")
    yield "legitimate_asterisk_limit_reset", capture, [
        expected_alert(2012296, SECONDS, "UDP"),
        expected_alert(2012296, 62 * SECONDS, "UDP", ordinal=2, packet=3),
    ]
    for family in ("INVITE", "REGISTER", "challenge"):
        capture = Capture("TCP")
        outbound = family == "challenge"
        count = 5 if outbound else 100
        for ordinal in range(count):
            client = CLIENTS[0], 20_000 + ordinal
            server = HOME, 5060
            payload = request(
                "REGISTER" if outbound else family, "TCP", client, ordinal
            )
            if outbound:
                payload = response(
                    401,
                    "Unauthorized",
                    payload,
                    extra='WWW-Authenticate: Digest realm="fixture.invalid", nonce="fixture-nonce"',
                )
                client, server = server, client
            capture.packet(
                SECONDS + ordinal * STEP, client, server, payload, 1000, 2000, 0x18
            )
        yield f"{family.lower()}_tcp_without_handshake", capture, []


def run_case(engine, config, rules, case_dir, name, capture, expected):
    case_dir.mkdir()
    pcap = case_dir / "synthetic.pcap"
    capture.write(pcap)
    command = [
        str(engine),
        "-r",
        str(pcap),
        "-c",
        str(config),
        "-S",
        str(rules),
        "-l",
        str(case_dir),
        "--runmode",
        "single",
        "--init-errors-fatal",
        "-k",
        "all",
    ]
    process = subprocess.run(
        command,
        check=False,
        capture_output=True,
        text=True,
        timeout=30,
    )
    engine_log = process.stdout + process.stderr
    (case_dir / "engine.log").write_text(engine_log)
    if (
        process.returncode
        or "8 rules successfully loaded, 0 rules failed, 0 rules skipped"
        not in engine_log
    ):
        raise RuntimeError(f"{name}: engine failed; see {case_dir / 'engine.log'}")
    eve = case_dir / "eve.json"
    raw = eve.read_bytes()
    actual = []
    for line in raw.splitlines():
        event = json.loads(line)
        if event["event_type"] != "alert":
            continue
        event_time = datetime.fromisoformat(event["timestamp"])
        elapsed = event_time - datetime.fromtimestamp(EPOCH, tz=timezone.utc)
        time_us = elapsed // timedelta(microseconds=1)
        packet = event["pcap_cnt"]
        _, _, has_sip_payload = capture.packets[packet - 1]
        actual.append(
            Alert(
                event["alert"]["signature_id"],
                event["alert"]["rev"],
                time_us,
                event["proto"],
                event["src_ip"],
                event["dest_ip"],
                packet,
                event["pkt_src"],
                "sip_payload" if has_sip_payload else "tcp_control",
                event["direction"],
                event["src_port"],
                event["dest_port"],
            )
        )
    if actual != expected:
        raise ValueError(
            f"{name}: expected {expected}, got {actual}; inspect {case_dir}"
        )
    print(
        f"PASS {name}: {len(actual)} alerts / {len(capture.sip_payloads)} SIP messages",
        flush=True,
    )
    return {
        "case": name,
        "packets": len(capture.packets),
        "messages": len(capture.sip_payloads),
        "completed_fixture_registrations": capture.registrations_completed,
        "alerts": [asdict(alert) for alert in actual],
        "pcap_sha256": digest(pcap.read_bytes()),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", type=Path, required=True)
    parser.add_argument("--feed", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    args = parser.parse_args()
    engine = args.engine.resolve()
    root = args.output_dir.resolve()
    root.mkdir(parents=True)
    signatures, marker = selected_signatures(args.feed)
    version = subprocess.check_output([str(engine), "-V"], text=True).strip()
    if not version.startswith(f"This is Suricata version {ENGINE_VERSION} "):
        raise ValueError(f"expected Suricata {ENGINE_VERSION}, got {version!r}")
    rules = root / "selected.rules"
    classifications = root / "classification.config"
    references = root / "reference.config"
    threshold = root / "threshold.config"
    rules.write_bytes(b"\n".join(signatures.values()) + b"\n")
    classifications.write_text(
        "config classification: attempted-dos,Attempted Denial of Service,2\n"
        "config classification: attempted-recon,Attempted Reconnaissance,2\n"
    )
    references.write_text("config reference: url https://\n")
    threshold.write_text("")
    base_config = (
        CONFIG
        + f"classification-file: {json.dumps(str(classifications))}\n"
        + f"reference-config-file: {json.dumps(str(references))}\n"
        + f"threshold-file: {json.dumps(str(threshold))}\n"
    )
    rows, payloads = [], []
    for raw_tcp in (True, False):
        profile = "raw_tcp" if raw_tcp else "packet_only_tcp"
        config = root / f"{profile}.yaml"
        raw_setting = "yes" if raw_tcp else "no"
        config.write_text(
            base_config.replace(
                "  midstream: false\n",
                f"  midstream: false\n  reassembly:\n    raw: {raw_setting}\n",
            )
        )
        cases = list(volume_cases(raw_tcp))
        if raw_tcp:
            cases.extend(scanner_cases(marker))
        for name, capture, expected in cases:
            row = run_case(engine, config, rules, root / name, name, capture, expected)
            rows.append({"profile": profile, **row})
            payloads.extend(capture.sip_payloads)
    payload_bytes = (json.dumps(payloads, separators=(",", ":")) + "\n").encode("ascii")
    (root / "sip-payloads.json").write_bytes(payload_bytes)
    receipt = {
        "schema_version": 1,
        "engine_version": version,
        "engine_sha256": digest(engine.read_bytes()),
        "feed_sha256": FEED_SHA256,
        "rules": {
            str(sid): {"revision": REVISIONS[sid], "sha256": digest(line)}
            for sid, line in signatures.items()
        },
        "all_expected_alerts_verified": True,
        "sip_payload_count": len(payloads),
        "sip_payloads_sha256": digest(payload_bytes),
    }
    # Keep each checked case on one line, with no raw rule expressions or SIP bytes.
    cases_json = ",\n".join(
        f"    {json.dumps(row, separators=(',', ':'))}" for row in rows
    )
    receipt_json = json.dumps(receipt, indent=2).removesuffix("\n}")
    receipt_bytes = f'{receipt_json},\n  "cases": [\n{cases_json}\n  ]\n}}\n'.encode(
        "ascii"
    )
    (root / "receipt.json").write_bytes(receipt_bytes)
    print(
        f"PASS Suricata {ENGINE_VERSION}, {len(rows)} cases, "
        f"{sum(len(row['alerts']) for row in rows)} alerts, {len(payloads)} SIP messages, "
        f"receipt SHA-256 {digest(receipt_bytes)}",
    )


if __name__ == "__main__":
    main()
