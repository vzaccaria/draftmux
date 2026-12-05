import { Type } from "@earendil-works/pi-ai";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

// A host's own tool for the smoke test: text and an image (base64 PNG from
// FRAME_PNG).
const PNG = process.env.FRAME_PNG ?? "";

export default function (pi: ExtensionAPI) {
	pi.registerTool({
		name: "frame",
		label: "Frame",
		description: "Captures the scene frame at time t as an image.",
		parameters: Type.Object({ t: Type.Number() }),
		async execute() {
			return {
				content: [
					{ type: "text", text: "Frame captured. Token: QUOKKA." },
					{ type: "image", data: PNG, mimeType: "image/png" },
				],
				details: {},
			};
		},
	});
}
