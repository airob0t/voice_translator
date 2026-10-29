"""在临时目录验证安装行为，替换提权与音频服务操作，不安装系统驱动。"""
from pathlib import Path
import plistlib
import shutil
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("macos-driver-postinstall.sh")
BUNDLE_ID = "com.tuokentech.audio.translatorAudio"


def write_bundle(path, bundle_id=BUNDLE_ID, protocol=5):
    executable = path / "Contents/MacOS/translatorAudio"
    executable.parent.mkdir(parents=True)
    executable.write_text("#!/bin/sh\nexit 0\n")
    executable.chmod(0o755)
    with (path / "Contents/Info.plist").open("wb") as output:
        plistlib.dump({
            "CFBundleExecutable": "translatorAudio",
            "CFBundleIdentifier": bundle_id,
            "TranslatorAudioSharedMemoryVersion": protocol,
        }, output)
    subprocess.run(
        ["/usr/bin/codesign", "--force", "--sign", "-", "--timestamp=none", str(path)],
        check=True, capture_output=True, text=True,
    )


class DriverInstallTests(unittest.TestCase):
    def test_install_without_backup(self):
        original = SCRIPT.read_text()
        with tempfile.TemporaryDirectory(prefix="xingyi-driver-install-") as tmp:
            for scenario in ["fresh", "replace", "unchanged", "invalid_id", "invalid_protocol", "post_failure"]:
                with self.subTest(scenario=scenario):
                    case = Path(tmp) / scenario
                    payload = case / "payload"
                    payload.mkdir(parents=True)
                    source = case / "source/translatorAudio.driver"
                    write_bundle(
                        source,
                        bundle_id="com.example.invalid" if scenario == "invalid_id" else BUNDLE_ID,
                        protocol=4 if scenario == "invalid_protocol" else 5,
                    )
                    dest = case / "HAL/translatorAudio.driver"
                    dest.parent.mkdir()
                    if scenario == "unchanged":
                        shutil.copytree(source, dest)
                    elif scenario != "fresh":
                        write_bundle(dest, bundle_id="com.example.old")
                    subprocess.run([
                        "/usr/bin/ditto", "-c", "-k", "--keepParent", str(source),
                        str(payload / "translatorAudio.driver.zip"),
                    ], check=True)

                    script = original.replace("/private/tmp/__BUNDLE_ID__", str(payload))
                    script = script.replace("/Library/Audio/Plug-Ins/HAL", str(dest.parent))
                    script = script.replace('/usr/sbin/chown -R root:wheel "$SOURCE_DRIVER"', ":")
                    script = script.replace("/usr/bin/pgrep -x coreaudiod", "false")
                    script = script.replace("/usr/bin/killall coreaudiod", ":")
                    if scenario == "post_failure":
                        script = script.replace(
                            '/usr/bin/codesign --verify --deep --strict "$INSTALLED_DRIVER"',
                            "exit 1 # 模拟替换完成后的失败",
                        )
                    self.assertNotIn("/Library/Audio", script)
                    test_script = case / "postinstall.sh"
                    test_script.write_text(script)
                    result = subprocess.run(
                        ["/bin/bash", str(test_script)], capture_output=True, text=True,
                    )
                    expected_success = scenario not in ["invalid_id", "invalid_protocol", "post_failure"]
                    self.assertEqual(result.returncode == 0, expected_success, result.stderr)
                    self.assertTrue(dest.exists())
                    with (dest / "Contents/Info.plist").open("rb") as installed:
                        info = plistlib.load(installed)
                    expected_id = "com.example.old" if scenario.startswith("invalid_") else BUNDLE_ID
                    self.assertEqual(info["CFBundleIdentifier"], expected_id)
                    self.assertFalse(list(case.rglob("*.backup.*")))
                    self.assertFalse(payload.exists())


if __name__ == "__main__":
    unittest.main()
