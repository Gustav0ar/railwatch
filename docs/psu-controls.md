# PSU control definitions

The first Cooling implementation disabled every physical model through an unconditional `None` profile. The TS control path now uses the vendor definitions below, rather than treating missing hardware qualification as absent device support. Supported USB product IDs are `808c` and `aa6f`.

## Sources

Static inspection of MSI Center 2.0.73.0, downloaded from [MSI's official installer](https://download.msi.com/uti_exe/desktop/MSI-Center.zip), located the bundled Power Supply Unit 1.0.0.36 feature. Its `API_Power Supply Unit.dll` SHA-256 is `4ab8734849248f1027a71f04b575e602ca1a3e6d0700c725f399f21317e27739`. The installer and DLL were extracted and decompiled, not executed. Proprietary binaries and decompiled source are not included in Railwatch.

`cPSU.SET_FAN_SETTING`, `C_PSU.Tx_SettingFan`, and the TS startup path pass mode 3 directly to the device for a saved customized profile. The previously captured MSI UI maps Performance to 1 and Customized to 3. The independent [MSI driver at revision 758a953](https://github.com/JackDoan/msi-psu/blob/758a953a16eff7f5fd83b3abbb18c88dce103021/msi-psu.c) also defines automatic as 1 and manual as 3, and clears duty to zero on return to automatic control. That driver targets the P family, so it corroborates the command convention; it does not establish TS hardware validation on its own.

## Commands and limits

All writes use opcode `50`. The final response must echo the command without the `FE` marker. MSI's `Set` implementation continues reading after an `FE` reply. Railwatch follows that behavior within its existing 400 ms deadline, without sending the request again. If only negative replies arrive, it reports that the command was not accepted; a lost reply remains an unknown outcome. No write is automatically retried.

| Command | Payload | Behavior |
| --- | --- | --- |
| `41` | Mode, reserved byte, requested duty | Mode 1 is firmware control, mode 3 is customized. Firmware requests carry zero duty. |
| `43` | Boolean byte | Allow or disallow zero-fan operation. Read back through `42`. |
| `C0` | Eight configuration bytes | GPU Safeguard enable, two encoded current limits and three timers. |
| `C2` | Empty | One-shot buzzer-switch command. No readable resulting on/off state is exposed. |
| `F1` | Empty | Explicit Save to PSU. MSI calls this after fan/zero-fan changes; Railwatch exposes it separately. |

The vendor's `OCP_Config_12V2x6` setters restrict overcurrent to 10–14 A, imbalance to 4–8 A, both trigger timers to 5–30, and warning time to 30–240. Current fields use unsigned Linear11. Railwatch preserves unchanged encoded bytes, including the observed 5.5 A imbalance limit, and rejects values that cannot be represented exactly. MSI's setter truncates newly assigned currents to whole amperes, but its getter and the device support fractional stored values. Railwatch retains that precision. The GUI and hardware write path share a validator for current ranges, timer ranges and exact encoding. Newly entered currents use milliamp integers and must be encodable without rounding, giving 0.125 A increments; unchanged device words retain their original representation. Invalid edits are rejected before confirmation, and invalid direct API calls are rejected before a write.

Timer fields use whole seconds. The [4Gamers Ai1600TS hands-on test](https://www.4gamers.com.tw/news/detail/78307/msi-mpg-ai1600ts-pcie5-review) describes both a sustained overcurrent fault and a 5.5 A imbalance triggering after 20 seconds. It also describes a three-minute warning period. [MSI's GPU Safeguard explanation](https://us.msi.com/blog/introducing-gpu-safeguard-advanced-gpu-protection-on-msi-next-gen-power-supplies) confirms that warning period. These model-specific durations match the observed register values 20, 20 and 180. The register-to-seconds mapping is inferred from that correspondence; the DLL itself exposes raw bytes without unit metadata. There is no evidence supporting the earlier external decompilation report's millisecond claim. Labels and confirmation use seconds without rescaling the stored bytes. Changing hardware protection requires an explicit review. Saving requires both fan and protection drafts to be applied or reverted first. It uses the applied device state.

## Verification scope

Fan and safeguard edits compare fresh values with the opened configuration and verify complete readback. Device ID and connection session are checked before every action. Save also checks the opened fan and safeguard state. Buzzer and save success means the device acknowledged the command; it does not claim an observed buzzer state or verified persistence after physical power loss.

After a failed GUI device action, the client reads `CoolingConfiguration` once. Successful refresh keeps the controls available and cancels the old confirmation while preserving fan and safeguard drafts on the same connection. Unrelated successful commands also preserve those drafts; matching apply readback clears only the corresponding editor. Failed refresh leaves editing disabled until settings can be read. Error text is displayed without the internal Varlink namespace or JSON quoting. A rejected buzzer command does not establish an alarm-only rule or justify guessing a different payload.

Transport and isolated-daemon tests cover model mapping, bounds, fractional-value preservation, stale edits, access control, readback mismatch, one-shot failure handling and reconnect invalidation. GUI tests exercise review and dispatch for all actions. Hardware validation results are recorded in `validation.md`.
