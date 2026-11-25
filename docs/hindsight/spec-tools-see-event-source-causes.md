# Spec tools see the event bus's sources

`ToolContext` has no `EventBus`, so `nd agentium spec list` can't flag a trigger
on an `anyone` source it would refuse: the refusal is only a log warning.

- headway:dave/believe-impact-crisp — the floor on anyone-caused triggers wanted a refusal column in `agentium_spec_list`; with no source causes in the tool context it went to a `tracing::warn!` per refused event and a footer line in `nd events sources`
