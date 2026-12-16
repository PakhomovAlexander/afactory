"""Decode OTLP/HTTP trace JSON using the official OpenTelemetry Protobuf types."""

import base64
import json
import re
import sys

from google.protobuf import json_format
from google.protobuf.descriptor import FieldDescriptor
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
    ExportTraceServiceRequest,
)


def protocol_json(document, descriptor, *, from_otlp):
    """Adapt the OTLP JSON deviations at the Protobuf descriptor boundary."""
    if not isinstance(document, dict):
        return document  # Leave malformed values for the Protobuf parser to reject.
    result = {}
    for field in descriptor.fields:
        key = field.json_name
        if key not in document:
            continue
        value = document[key]
        if field.type == FieldDescriptor.TYPE_MESSAGE:
            if field.is_repeated and isinstance(value, list):
                value = [
                    protocol_json(item, field.message_type, from_otlp=from_otlp)
                    for item in value
                ]
            elif not field.is_repeated:
                value = protocol_json(value, field.message_type, from_otlp=from_otlp)
        elif key in {"traceId", "spanId", "parentSpanId"} and value is not None:
            if from_otlp:
                width = 32 if key == "traceId" else 16
                if not isinstance(value, str) or not re.fullmatch(
                    rf"[0-9a-fA-F]{{{width}}}", value
                ):
                    raise ValueError(f"invalid OTLP {key}")
                value = base64.b64encode(bytes.fromhex(value)).decode("ascii")
            else:
                value = base64.b64decode(value).hex()
        elif from_otlp and field.type == FieldDescriptor.TYPE_ENUM:
            if type(value) is not int and value is not None:
                raise ValueError(f"invalid OTLP enum {key}")
        result[key] = value
    return result


def main():
    request = ExportTraceServiceRequest()
    try:
        # Let Protobuf decode types, oneofs and numeric bounds. OTLP ignores
        # unknown keys and uses hexadecimal IDs and numeric enums.
        document = json.load(sys.stdin)
        json_format.ParseDict(
            protocol_json(document, request.DESCRIPTOR, from_otlp=True), request
        )
        decoded = json_format.MessageToDict(request, use_integers_for_enums=True)
        json.dump(protocol_json(decoded, request.DESCRIPTOR, from_otlp=False), sys.stdout)
    except (ValueError, json_format.ParseError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
