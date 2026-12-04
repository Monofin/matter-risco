"""Check the bench service from a different wired host. Requires dnslib."""
import argparse
import ipaddress
import secrets
import socket
import struct
import time

from dnslib import DNSHeader, DNSQuestion, DNSRecord, QTYPE

NAME = "waveshare-s3-bench.local."
SERVICE = "_s3bench._udp.local."
INSTANCE = "waveshare-s3-bench." + SERVICE
GROUP = "ff02::fb"


def discover(ifindex, queries):
    records = {}
    with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
        sock.bind(("::", 5353))
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_JOIN_GROUP,
                        socket.inet_pton(socket.AF_INET6, GROUP) + struct.pack("@I", ifindex))
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_MULTICAST_IF, ifindex)
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_MULTICAST_HOPS, 255)
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_RECVHOPLIMIT, 1)
        sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_RECVPKTINFO, 1)
        for _ in range(4):
            for name, kind in queries:
                packet = DNSRecord(DNSHeader(id=0, rd=0), q=DNSQuestion(name, getattr(QTYPE, kind)))
                sock.sendto(packet.pack(), (GROUP, 5353, 0, ifindex))
            until = time.monotonic() + 1.5
            while time.monotonic() < until:
                sock.settimeout(max(until - time.monotonic(), .001))
                try:
                    data, ancillary, _, peer = sock.recvmsg(9000, 128)
                except TimeoutError:
                    break
                pktinfo = next((v for level,k,v in ancillary if level == socket.IPPROTO_IPV6 and k == socket.IPV6_PKTINFO), b"")
                hop = next((struct.unpack("@i",v)[0] for level,k,v in ancillary if level == socket.IPPROTO_IPV6 and k == socket.IPV6_HOPLIMIT), 0)
                if peer[1] != 5353 or hop != 255 or len(pktinfo) != 20:
                    continue
                dest, receiving_if = struct.unpack("@16sI", pktinfo)
                if receiving_if != ifindex or socket.inet_ntop(socket.AF_INET6, dest) != GROUP:
                    continue
                packet = DNSRecord.parse(data)
                if not packet.header.qr:
                    continue
                for rr in packet.rr + packet.ar:
                    key = str(rr.rname).lower(), QTYPE[rr.rtype]
                    if key in queries:
                        records[key] = rr.rdata, ipaddress.IPv6Address(peer[0])
                if records.keys() == queries:
                    return records
    raise RuntimeError(f"Missing fresh IPv6 multicast answers for {queries - records.keys()}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("interface")
    args = parser.parse_args()
    idx = socket.if_nametoindex(args.interface)
    keys = {(NAME, "AAAA"), (SERVICE, "PTR"), (INSTANCE, "SRV"), (INSTANCE, "TXT")}
    rows = discover(idx, keys)
    ip = ipaddress.IPv6Address(str(rows[NAME, "AAAA"][0]))
    assert ip.is_link_local and all(source == ip for _, source in rows.values())
    assert str(rows[SERVICE, "PTR"][0]) == INSTANCE
    srv = rows[INSTANCE, "SRV"][0]
    assert str(srv.target) == NAME and srv.port == 42326
    assert b"ram=pass" in rows[INSTANCE, "TXT"][0].data
    print(f"PASS IPv6 multicast DNS-SD PTR/SRV/TXT/AAAA, hop limit 255 on {args.interface}", flush=True)
    with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as sock:
        sock.connect((str(ip), srv.port, 0, idx))
        sock.settimeout(3)
        for _ in range(3):
            nonce = secrets.token_bytes(16)
            sock.send(nonce)
            assert sock.recv(128) == b"PSRAM-PASS:8388608:2:" + nonce
    print("PASS three fresh IPv6 round trips following two full 8 MiB PSRAM passes")


if __name__ == "__main__":
    main()
