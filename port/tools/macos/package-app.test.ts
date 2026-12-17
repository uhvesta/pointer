import { expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

const packageApp = readFileSync(join(import.meta.dir, 'package-app'), 'utf8');

// The hardened runtime denies a capture device unless the bundle both declares why it wants it (Info.plist) and is
// signed for it (build/azure-pipelines/darwin/app-entitlements.plist). Missing either one fails silently at runtime,
// with no prompt and no entry in System Settings, so the only cheap guard is the packaging script itself.
test('the packaged app asks for the microphone and the camera and is signed for both', () => {
	for (const key of ['NSMicrophoneUsageDescription', 'NSCameraUsageDescription']) {
		expect(packageApp).toContain(`\t${key}: \``);
	}
	for (const entitlement of ['com.apple.security.device.audio-input', 'com.apple.security.device.camera']) {
		expect(packageApp).toContain(`<key>${entitlement}</key><true/>`);
	}
});
