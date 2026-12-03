"""Current af wire identities also used to generate the Rust constants."""
from pathlib import Path


def _constants():
    inventory = Path(__file__).with_name("af_wire_versions.tsv")
    constants = {}
    for row in __loader__.get_data(str(inventory)).decode("utf-8").splitlines():
        _, family, field, value = row.split("\t")
        key = family, field
        if key in constants or field not in ("schema", "version", "artifact", "resource"):
            raise ValueError(f"Invalid wire version entry for {key!r}")
        constants[key] = int(value) if field == "version" else value
    return constants


CONSTANTS = _constants()


def current_const(family, field="schema"):
    return CONSTANTS[family, field]


def current_schema_filename(family):
    """Select the resource by payload generation when the CAS generation differs."""
    schema = CONSTANTS.get((family, "schema"))
    if schema is not None:
        version = schema.rsplit("@", 1)[-1].rsplit("/", 1)[-1]
    elif (family, "version") in CONSTANTS:
        version = current_const(family, "version")
    elif (family, "resource") in CONSTANTS:
        version = current_const(family, "resource")
    else:
        version = current_const(family, "artifact").rsplit("@", 1)[1]
    return f"{family}-v{version}.json"
