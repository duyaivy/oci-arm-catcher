#!/usr/bin/env python3
"""Loopback demo and integration-test server. Uses no Oracle credentials."""
from contextlib import suppress
import json
import os
import socket
import sys
import time
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

FAILS = int(os.environ.get("MOCK_FAILS", "2"))
MODE = os.environ.get("MOCK_MODE", "capacity")
REGION = "us-ashburn-1"
HOME_REGION = os.environ.get("MOCK_HOME_REGION", REGION)
ADS = [f"Abcd:US-ASHBURN-AD-{n}" for n in (1, 2, 3)]
IMAGE = f"ocid1.image.oc1.{REGION}.aaaademoubuntu2404arm"
TENANCY = "ocid1.tenancy.oc1..mock"
RESIZE = MODE.startswith("resize")
COMPARTMENT = "ocid1.compartment.oc1..mock" if MODE in {"resize_child", "resize_foreign"} else TENANCY
SUBNET = f"ocid1.subnet.oc1.{REGION}.aaaademoprivatesubnet"
INSTANCE = f"ocid1.instance.oc1.{REGION}.aaaaarmfree"
BOOT = f"ocid1.bootvolume.oc1.{REGION}.boot"
VNIC = f"ocid1.vnic.oc1.{REGION}.vnic"
NAME = "Canonical-Ubuntu-24.04-aarch64-2026.10.01-0"
attempts = 0
updates = 0
instance = None
public_ip = None


def record(entry):
    if filename := os.environ.get("MOCK_TRACE"):
        with open(filename, "a", encoding="utf-8") as trace:
            trace.write(json.dumps(entry) + "\n")


def override(name, default):
    path = os.environ.get(name)
    if path and os.path.isfile(path):
        with open(path, encoding="utf-8") as fixture:
            return json.load(fixture)
    return default


def created(token="", details=None):
    details = details or {}
    return {
        "id": INSTANCE,
        "displayName": details.get("displayName", "arm-free-1"),
        "lifecycleState": "RUNNING",
        "region": REGION,
        "compartmentId": COMPARTMENT,
        "imageId": IMAGE,
        "availabilityDomain": details.get("availabilityDomain", ADS[0]),
        "shape": "VM.Standard.A1.Flex",
        "shapeConfig": details.get("shapeConfig", {"ocpus": 1, "memoryInGBs": 6}),
        "timeCreated": "2026-12-12T00:00:00Z",
        "freeformTags": details.get("freeformTags", {"oci-arm-catcher-request": token}),
    }


def billing_row(amount):
    day = datetime.now(timezone.utc).date()
    return {"computedAmount": amount, "currency": "USD",
            "timeUsageStarted": f"{day - timedelta(days=2)}T00:00:00Z",
            "timeUsageEnded": f"{day - timedelta(days=1)}T00:00:00Z"}


class Handler(BaseHTTPRequestHandler):
    def reply(self, status, body, headers=None):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("opc-request-id", "mock-request")
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        try:
            self.wfile.write(data)
        except BrokenPipeError:
            pass

    def do_GET(self):
        parsed = urlsplit(self.path)
        path = parsed.path
        record({"method": "GET", "path": self.path})
        if path.endswith("/regionSubscriptions"):
            self.reply(200, [{"regionName": HOME_REGION, "isHomeRegion": True}])
        elif path.endswith("/availabilityDomains"):
            self.reply(200, [{"name": ad} for ad in ADS])
        elif path.endswith("/compartments"):
            self.reply(200, [] if MODE == "resize_foreign" else [
                {"id": "ocid1.compartment.oc1..target", "lifecycleState": "ACTIVE"},
                {"id": "ocid1.compartment.oc1..mock", "lifecycleState": "ACTIVE"},
            ])
        elif path.endswith("/subscriptions"):
            if MODE == "osp_forbidden":
                self.reply(404, {"code": "NotAuthorizedOrNotFound", "message": "refused SECRET_IN_BODY"})
                return
            plan, upgrade = ("PAYG", "UPGRADED") if MODE.startswith("payg") else ("FREE_TIER", "PROMO")
            if MODE == "paid":
                plan = "PAYG"
            self.reply(200, {"items": override("MOCK_SUBSCRIPTIONS", [{"planType": plan, "upgradeState": upgrade}])})
        elif path.endswith("/limitDefinitions"):
            service = parse_qs(parsed.query)["serviceName"][0]
            scopes = (
                {"total-storage-gb": "REGION" if MODE == "resize_regional_storage" else "AD"}
                if service == "block-storage" else
                {"standard-a1-core-count": "AD", "standard-a1-memory-count": "AD",
                 "standard-a1-core-regional-count": "REGION", "standard-a1-memory-regional-count": "REGION"}
            )
            if MODE == "missing_regional":
                scopes.pop("standard-a1-memory-regional-count", None)
            self.reply(200, [{"name": name, "scopeType": scope} for name, scope in scopes.items()])
        elif path.endswith("/resourceAvailability"):
            name = path.split("/")[-2]
            used = 190 if MODE == "quota" and name == "total-storage-gb" else 0
            query = parse_qs(parsed.query)
            ad = query.get("availabilityDomain", [None])[0]
            if ad in (None, ADS[1]):
                used = {
                    "payg_core_quota": {"standard-a1-core-count": 2, "standard-a1-core-regional-count": 2},
                    "payg_memory_quota": {"standard-a1-memory-count": 7, "standard-a1-memory-regional-count": 7},
                    "payg_storage_quota": {"total-storage-gb": 51},
                }.get(MODE, {}).get(name, used)
            observed = instance or (created() if RESIZE else None)
            if observed and MODE != "resize_missing_usage" and ad in (None, observed["availabilityDomain"]):
                shape = observed["shapeConfig"]
                used = {
                    "standard-a1-core-count": shape["ocpus"],
                    "standard-a1-core-regional-count": shape["ocpus"],
                    "standard-a1-memory-count": shape["memoryInGBs"],
                    "standard-a1-memory-regional-count": shape["memoryInGBs"],
                    "total-storage-gb": 100 if RESIZE else 50,
                }[name]
            if MODE == "resize_inconsistent_usage" and name == "standard-a1-core-regional-count":
                used = 0
            available = 200
            if (MODE == "payg_target_quota" and query["compartmentId"] != [TENANCY]
                or MODE in {"resize_regional_zero", "regional_zero"} and "-regional-" in name
                or MODE == "multi_quota" and name == "total-storage-gb"):
                available = 50 if MODE == "multi_quota" else 0
            if RESIZE and name == "total-storage-gb":
                available = 0
            self.reply(200, {} if MODE == "unknown" else {"used": int(used), "fractionalUsage": used, "available": available})
        elif path.endswith("/subnets"):
            self.reply(200, [{
                "id": SUBNET, "displayName": "private-subnet", "cidrBlock": "10.0.0.0/24",
                "prohibitPublicIpOnVnic": True,
            }])
        elif path.endswith(f"/subnets/{SUBNET}"):
            subnet = {"lifecycleState": "AVAILABLE", "cidrBlock": "10.0.0.0/24"}
            if MODE != "unknown_subnet":
                subnet["prohibitPublicIpOnVnic"] = not MODE.startswith("public")
            self.reply(200, subnet)
        elif path.endswith("/images"):
            self.reply(200, [{"id": IMAGE, "displayName": NAME}])
        elif path.endswith(f"/images/{IMAGE}") and MODE != "missing_image":
            self.reply(200, {
                "id": IMAGE, "displayName": NAME, "lifecycleState": "AVAILABLE",
                "operatingSystem": "Canonical Ubuntu", "operatingSystemVersion": "24.04",
                "compartmentId": None, "sizeInMBs": 47694, "listingType": "NONE",
            })
        elif path.endswith("/shapes/VM.Standard.A1.Flex"):
            self.reply(200, {"shape": "VM.Standard.A1.Flex"})
        elif path.endswith("/instances"):
            candidates = instance or (created() if RESIZE or MODE == "existing" else None)
            name = parse_qs(parsed.query).get("displayName", [None])[0]
            result = [candidates] if candidates and name in (None, candidates["displayName"]) else []
            self.reply(200, result)
        elif path.endswith(f"/instances/{INSTANCE}"):
            self.reply(200, instance or created(), {"etag": f'\"v{1 + updates}\"'} if MODE != "resize_no_etag" else {})
        elif path.endswith("/bootVolumeAttachments"):
            self.reply(200, [{"lifecycleState": "ATTACHED", "bootVolumeId": BOOT}])
        elif path.endswith(f"/bootVolumes/{BOOT}"):
            self.reply(200, {"sizeInGBs": 100 if RESIZE else 50, "vpusPerGB": 10})
        elif path.endswith("/vnicAttachments"):
            self.reply(200, [{"lifecycleState": "ATTACHED", "vnicId": VNIC}])
        elif path.endswith(f"/vnics/{VNIC}"):
            self.reply(200, {
                "subnetId": SUBNET, "isPrimary": True, "privateIp": "10.0.0.44",
                "publicIp": public_ip,
            })
        else:
            self.reply(404, {"code": "NotFound", "message": "Unexpected mock GET"})

    def do_POST(self):
        global attempts, instance, public_ip
        details = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
        token = self.headers.get("opc-retry-token")
        record({"method": "POST", "path": self.path, "token": token, "details": details})
        parsed = urlsplit(self.path)
        if parsed.path == "/20200107/usage":
            if MODE == "payg_billing_forbidden":
                self.reply(403, {"code": "NotAuthorized", "message": "refused SECRET_IN_BODY"})
                return
            if MODE == "payg_billing_throttle":
                self.reply(429, {"code": "TooManyRequests", "message": "Slow down"}, {"Retry-After": "1800"})
                return
            if MODE == "payg_billing_paginated" and not parsed.query:
                self.reply(200, {"items": [billing_row(0)]}, {"opc-next-page": "+next/page="})
                return
            if MODE == "resize_billing_incomplete":
                if not parsed.query:
                    self.reply(200, {"items": [billing_row(0)]}, {"opc-next-page": "next"})
                else:
                    self.reply(200, {})
                return
            amount = 0 if MODE.startswith("payg") or RESIZE else 1.25
            if (MODE == "payg_billing_paginated" and parsed.query == "page=%2Bnext%2Fpage%3D") or (
                MODE == "payg_billing_after_launch" and instance
            ):
                amount = 0.0000001
            self.reply(200, {"items": override("MOCK_BILLING", [billing_row(amount)])})
            return
        if self.path != "/20160918/instances":
            self.reply(404, {"code": "NotFound", "message": "Unexpected mock POST"})
            return
        attempts += 1
        if MODE == "capacity" and attempts <= FAILS:
            self.reply(500, {"code": "InternalError", "message": "Out of host capacity."})
        elif MODE == "throttle":
            self.reply(429, {"code": "TooManyRequests", "message": "Slow down"}, {"Retry-After": "1800"})
        elif MODE in {"401", "403"}:
            self.reply(int(MODE), {"code": "NotAuthorized", "message": "refused SECRET_IN_BODY"})
        elif MODE == "server_error" and attempts == 1:
            self.reply(503, {"code": "ServiceUnavailable", "message": "upstream unavailable"})
        elif MODE == "network_timeout" and attempts == 1:
            time.sleep(26)
            self.reply(503, {"code": "ServiceUnavailable", "message": "upstream unavailable"})
        elif MODE == "ambiguous" and attempts == 1:
            instance = created(token, details)
            self.connection.shutdown(socket.SHUT_RDWR)
            self.connection.close()
        else:
            instance = created(token, details)
            if details["createVnicDetails"]["assignPublicIp"] and MODE != "public_missing_ip":
                public_ip = "203.0.113.42"
            self.reply(200, instance)

    def do_PUT(self):
        global updates, instance
        details = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))))
        etag = self.headers.get("if-match")
        token = self.headers.get("opc-retry-token")
        record({"method": "PUT", "path": self.path, "etag": etag, "token": token, "details": details})
        if MODE == "resize_throttle":
            self.reply(429, {"code": "TooManyRequests", "message": "Slow down"}, {"Retry-After": "1800"})
        elif MODE == "resize_capacity" and not updates:
            updates += 1
            self.reply(500, {"code": "InternalError", "message": "Out of host capacity."})
        elif MODE == "resize_ambiguous":
            self.reply(500, {"code": "InternalError", "message": "SECRET_IN_BODY"})
        elif MODE == "resize_conflict":
            self.reply(412, {"code": "NoEtagMatch", "message": "Changed"})
        else:
            if MODE == "resize_inflight":
                time.sleep(2)
            if etag != f'"v{1 + updates}"' or not token or details.keys() != {"shapeConfig"}:
                self.reply(400, {"code": "InvalidParameter", "message": "Expected conditional shape update"})
                return
            updates += 1
            instance = created("", details)
            if MODE in {"resize_lost", "resize_inflight"}:
                with suppress(OSError):
                    self.connection.shutdown(socket.SHUT_RDWR)
                self.connection.close()
            else:
                self.reply(200, instance)

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8799
    with ThreadingHTTPServer(("127.0.0.1", port), Handler) as server:
        print(server.server_port, flush=True)
        server.serve_forever()
