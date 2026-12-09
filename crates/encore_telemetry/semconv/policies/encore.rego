package after_resolution

import rego.v1

# Encore references only stable upstream conventions; everything else is
# defined under `encore.*` (see telemetry ADR 0004).

signal_name(signal) := object.get(signal, "type", object.get(signal, "name", ""))

# Signals Encore defines. An imported upstream signal is used as upstream
# defines it, opt-in attributes of any stability included.
signal_attrs contains [kind, signal_name(signal), attr] if {
	some kind in ["spans", "events", "metrics"]
	signal := input.registry[kind][_]
	not signal.provenance.source
	attr := signal.attributes[_]
}

signal_attrs contains ["attribute_groups", group.id, attr] if {
	group := input.registry.attribute_groups[_]
	attr := group.attributes[_]
}

signal_attrs contains ["entities", entity.type, attr] if {
	entity := input.registry.entities[_]
	some group in ["identity", "description"]
	attr := object.get(entity, group, [])[_]
}

deny contains finding if {
	some [kind, name, attr] in signal_attrs
	attr.provenance.source
	attr.stability != "stable"
	finding := {
		"id": "encore_unstable_upstream_ref",
		"context": {"signal": name, "attribute": attr.key, "stability": attr.stability},
		"message": sprintf("%s '%s' references upstream attribute '%s' with stability '%s'; only stable upstream attributes may be referenced, define an `encore.*` attribute instead.", [kind, name, attr.key, attr.stability]),
		"level": "violation",
	}
}

deny contains finding if {
	some kind in ["spans", "events", "metrics"]
	signal := input.registry[kind][_]
	signal.provenance.source
	signal.stability != "stable"
	finding := {
		"id": "encore_unstable_upstream_import",
		"context": {"signal": signal_name(signal), "stability": signal.stability},
		"message": sprintf("%s '%s' is imported from upstream with stability '%s'; only stable upstream signals may be imported.", [kind, signal_name(signal), signal.stability]),
		"level": "violation",
	}
}

deny contains finding if {
	attr := input.registry.attributes[_]
	not startswith(attr.key, "encore.")
	finding := {
		"id": "encore_attribute_namespace",
		"context": {"attribute": attr.key},
		"message": sprintf("Attribute '%s' is defined by Encore but is not in the `encore.*` namespace.", [attr.key]),
		"level": "violation",
	}
}
