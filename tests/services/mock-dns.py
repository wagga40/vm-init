#!/usr/bin/env python3
"""Minimal offline RFC 1035 + EDNS0 DNS responder (UDP and TCP) for service tests.

Accepts the same --listen/--port flags that dnsproxy.service passes (ignoring
upstream/bootstrap/cache flags) and answers IN A queries with a fixed IPv4
address while returning NOERROR/NODATA for other record types.
"""

from __future__ import annotations

import argparse
import signal
import socket
import struct
import sys
import threading

EDNS0_OPT_RR = b"\x00" + struct.pack("!HHIH", 41, 1232, 0, 0)


def skip_name(buf: bytes, offset: int) -> int:
    length_buf = len(buf)
    while offset < length_buf:
        label_len = buf[offset]
        if label_len == 0:
            return offset + 1
        if (label_len & 0xC0) == 0xC0:
            if offset + 2 > length_buf:
                raise ValueError("truncated compression pointer")
            return offset + 2
        if (label_len & 0xC0) != 0:
            raise ValueError("invalid DNS label header")
        offset += 1 + label_len
        if offset > length_buf:
            raise ValueError("truncated DNS label")
    raise ValueError("unterminated DNS name")


def build_response(request: bytes, answer_ipv4: bytes) -> bytes | None:
    if len(request) < 12:
        return None

    txid, req_flags, qdcount, ancount, nscount, arcount = struct.unpack(
        "!HHHHHH", request[:12]
    )
    opcode = (req_flags >> 11) & 0x0F
    rd = req_flags & 0x0100

    if opcode != 0:
        flags = 0x8000 | (req_flags & 0x7900) | 0x0080 | 4  # NOTIMP
        return struct.pack("!HHHHHH", txid, flags, 0, 0, 0, 0)

    if qdcount < 1:
        flags = 0x8000 | rd | 0x0080 | 1  # FORMERR
        return struct.pack("!HHHHHH", txid, flags, 0, 0, 0, 0)

    try:
        q_name_end = skip_name(request, 12)
    except ValueError:
        flags = 0x8000 | rd | 0x0080 | 1  # FORMERR
        return struct.pack("!HHHHHH", txid, flags, 0, 0, 0, 0)

    if q_name_end + 4 > len(request):
        flags = 0x8000 | rd | 0x0080 | 1  # FORMERR
        return struct.pack("!HHHHHH", txid, flags, 0, 0, 0, 0)

    qtype, qclass = struct.unpack("!HH", request[q_name_end : q_name_end + 4])
    q_end = q_name_end + 4
    raw_question = request[12:q_end]

    has_opt = False
    cur = q_end
    try:
        for _ in range(qdcount - 1):
            cur = skip_name(request, cur) + 4
        for _ in range(ancount + nscount):
            cur = skip_name(request, cur)
            if cur + 10 > len(request):
                raise ValueError("truncated record")
            rdlen = struct.unpack("!H", request[cur + 8 : cur + 10])[0]
            cur += 10 + rdlen
        for _ in range(arcount):
            cur = skip_name(request, cur)
            if cur + 10 > len(request):
                raise ValueError("truncated additional record")
            rr_type, _, _, rdlen = struct.unpack("!HHIH", request[cur : cur + 10])
            if rr_type == 41:
                has_opt = True
                break
            cur += 10 + rdlen
    except ValueError:
        pass

    # QR=1, OPCODE=0, AA=1, TC=0, RD=req.RD, RA=1, RCODE=0 (NOERROR)
    resp_flags = 0x8000 | 0x0400 | rd | 0x0080
    if qclass == 1 and qtype == 1:
        resp_ancount = 1
        answer_rr = struct.pack("!HHHIH", 0xC00C, 1, 1, 30, 4) + answer_ipv4
    else:
        resp_ancount = 0
        answer_rr = b""

    resp_arcount = 1 if has_opt else 0
    opt_rr = EDNS0_OPT_RR if has_opt else b""

    header = struct.pack(
        "!HHHHHH", txid, resp_flags, 1, resp_ancount, 0, resp_arcount
    )
    return header + raw_question + answer_rr + opt_rr


def recv_exact(conn: socket.socket, count: int) -> bytes | None:
    chunks = bytearray()
    while len(chunks) < count:
        chunk = conn.recv(count - len(chunks))
        if not chunk:
            return None
        chunks.extend(chunk)
    return bytes(chunks)


def handle_tcp_client(conn: socket.socket, answer_ipv4: bytes) -> None:
    with conn:
        conn.settimeout(5.0)
        try:
            while True:
                prefix = recv_exact(conn, 2)
                if prefix is None:
                    return
                (msg_len,) = struct.unpack("!H", prefix)
                if msg_len == 0:
                    return
                payload = recv_exact(conn, msg_len)
                if payload is None:
                    return
                reply = build_response(payload, answer_ipv4)
                if reply is None:
                    return
                conn.sendall(struct.pack("!H", len(reply)) + reply)
        except OSError:
            return


def serve_udp(
    udp_sock: socket.socket, answer_ipv4: bytes, stop_event: threading.Event
) -> None:
    udp_sock.settimeout(0.5)
    while not stop_event.is_set():
        try:
            data, peer = udp_sock.recvfrom(4096)
        except socket.timeout:
            continue
        except OSError:
            break
        reply = build_response(data, answer_ipv4)
        if reply is not None:
            try:
                udp_sock.sendto(reply, peer)
            except OSError:
                if stop_event.is_set():
                    break


def serve_tcp(
    tcp_sock: socket.socket, answer_ipv4: bytes, stop_event: threading.Event
) -> None:
    tcp_sock.settimeout(0.5)
    while not stop_event.is_set():
        try:
            conn, _ = tcp_sock.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        threading.Thread(
            target=handle_tcp_client, args=(conn, answer_ipv4), daemon=True
        ).start()


def main() -> int:
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--listen", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=5353)
    parser.add_argument("--answer", default="192.0.2.53")
    args, _ = parser.parse_known_args()

    answer_ipv4 = socket.inet_aton(args.answer)
    family = socket.AF_INET6 if ":" in args.listen else socket.AF_INET

    udp_sock = socket.socket(family, socket.SOCK_DGRAM)
    udp_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    udp_sock.bind((args.listen, args.port))

    tcp_sock = socket.socket(family, socket.SOCK_STREAM)
    tcp_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    tcp_sock.bind((args.listen, args.port))
    tcp_sock.listen(64)

    stop_event = threading.Event()

    def handle_signal(_signum: int, _frame: object) -> None:
        stop_event.set()

    signal.signal(signal.SIGTERM, handle_signal)
    signal.signal(signal.SIGINT, handle_signal)

    udp_thread = threading.Thread(
        target=serve_udp, args=(udp_sock, answer_ipv4, stop_event), daemon=True
    )
    tcp_thread = threading.Thread(
        target=serve_tcp, args=(tcp_sock, answer_ipv4, stop_event), daemon=True
    )
    udp_thread.start()
    tcp_thread.start()

    try:
        while not stop_event.is_set():
            stop_event.wait(0.5)
    finally:
        stop_event.set()
        udp_sock.close()
        tcp_sock.close()

    return 0


if __name__ == "__main__":
    sys.exit(main())
