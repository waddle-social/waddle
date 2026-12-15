import { $ } from "bun";

process.chdir("apps/apple");
await $`xcodegen generate`;
await $`xcodebuild -resolvePackageDependencies -project Waddle.xcodeproj -scheme Waddle-macOS-Direct`;

const project = Bun.YAML.parse(await Bun.file("project.yml").text()) as {
  packages: { LiveKit: { exactVersion: string } };
};
const expected = project.packages.LiveKit.exactVersion;
const resolved = await Bun.file("Waddle.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved").json();
const sdk = resolved.pins.find((pin: { identity: string }) => pin.identity === "client-sdk-swift");
if (!expected || sdk?.state.version !== expected) {
  throw new Error("Xcode did not resolve the exact LiveKit SDK from project.yml");
}
