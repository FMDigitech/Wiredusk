use wiredusk_extension_sdk::{InterfaceTweak, InterfaceTweaksOutput, Invocation};

// Serein implements the behavior; activation only asks for it while the plugin is enabled.
fn activate(input: Invocation) -> InterfaceTweaksOutput {
	InterfaceTweaksOutput {
		interface_tweaks: (input.action == "activate")
			.then(|| vec![InterfaceTweak::AnonymousUploadNames]),
		..Default::default()
	}
}

wiredusk_extension_sdk::export!(activate);
