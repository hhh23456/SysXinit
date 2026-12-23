#!/usr/bin/env python3
"""systemd2rc 的单元测试。

跑法：
    python3 -m unittest discover -s tools/systemd2rc/tests -v
"""

import io
import os
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.dirname(HERE))

import systemd2rc as s2r  # noqa: E402


def make_root(files: dict[str, str]) -> str:
    """造一个假的文件系统根：路径 → 内容。以 '-> ' 开头的内容表示符号链接。"""
    root = tempfile.mkdtemp(prefix="s2r-")
    for path, content in files.items():
        full = os.path.join(root, path.lstrip("/"))
        os.makedirs(os.path.dirname(full), exist_ok=True)
        if content.startswith("-> "):
            os.symlink(content[3:], full)
        else:
            with open(full, "w", encoding="utf-8") as fh:
                fh.write(content)
    return root


def run_tool(argv):
    out = io.StringIO()
    with redirect_stdout(out):
        code = s2r.main(argv)
    return code, out.getvalue()


class TestUnitParsing(unittest.TestCase):
    def test_duplicate_keys_and_continuations(self):
        root = make_root({"/usr/lib/systemd/system/demo.service": (
            "[Unit]\n"
            "Description=demo \\\n"
            "   service\n"
            "After=a.service\n"
            "After=b.service\n"
            "[Service]\n"
            "ExecStart=/bin/true --flag \\\n"
            "    --other\n"
            "ExecStart=\n"
            "ExecStart=/bin/false\n"
        )})
        units = s2r.UnitSet(root)
        unit = units.find("demo.service")
        self.assertEqual(unit.description, "demo service")
        self.assertEqual(unit.get_all("Unit", "After"), ["a.service", "b.service"])
        # 空值会清空之前的赋值
        self.assertEqual(unit.get_all("Service", "ExecStart"), ["/bin/false"])
        shutil.rmtree(root)

    def test_comments_and_unknown_sections(self):
        root = make_root({"/usr/lib/systemd/system/demo.service": (
            "# leading comment\n"
            "; another comment\n"
            "[Unit]\n"
            "Description=ok\n"
            "[Weird Section]\n"
            "Key=Value\n"
        )})
        unit = s2r.UnitSet(root).find("demo.service")
        self.assertEqual(unit.description, "ok")
        self.assertEqual(unit.get("Weird Section", "Key"), "Value")
        shutil.rmtree(root)


class TestExecParsing(unittest.TestCase):
    def setUp(self):
        self.root = make_root({"/usr/lib/systemd/system/demo@.service":
                               "[Service]\nExecStart=/bin/true\n"})
        self.unit = s2r.UnitSet(self.root).find("demo@x.service")

    def tearDown(self):
        shutil.rmtree(self.root)

    def test_prefixes(self):
        argv, ignore = s2r.parse_exec("-/usr/bin/foo --bar", self.unit)
        self.assertEqual(argv, ["/usr/bin/foo", "--bar"])
        self.assertTrue(ignore)

        argv, ignore = s2r.parse_exec("+/usr/bin/foo", self.unit)
        self.assertEqual(argv, ["/usr/bin/foo"])
        self.assertFalse(ignore)

    def test_argv0_prefix(self):
        argv, _ = s2r.parse_exec("@/usr/bin/name /usr/bin/real --x", self.unit)
        self.assertEqual(argv, ["/usr/bin/real", "--x"])

    def test_specifiers(self):
        self.assertEqual(s2r.expand_specifiers("%N-%i", "demo@x.service", "x"), "demo@x-x")
        self.assertEqual(s2r.expand_specifiers("%t/foo", "demo.service"), "/run/foo")

    def test_quoted_arguments(self):
        argv, _ = s2r.parse_exec('/usr/bin/foo --msg="hello world"', self.unit)
        self.assertEqual(argv, ["/usr/bin/foo", "--msg=hello world"])


class TestTimerConversion(unittest.TestCase):
    def test_shortcuts(self):
        self.assertEqual(s2r.oncalendar_to_cron("daily"), "0 0 * * *")
        self.assertEqual(s2r.oncalendar_to_cron("hourly"), "0 * * * *")
        self.assertEqual(s2r.oncalendar_to_cron("weekly"), "0 0 * * 1")

    def test_common_patterns(self):
        self.assertEqual(s2r.oncalendar_to_cron("*-*-* 6,18:00"), "0 6,18 * * *")
        self.assertEqual(s2r.oncalendar_to_cron("*-*-* 07..23:30"), "30 7-23 * * *")
        self.assertEqual(s2r.oncalendar_to_cron("Mon..Fri *-*-* 05:00"), "0 5 * * 1-5")
        self.assertEqual(s2r.oncalendar_to_cron("*-*-* 03:15"), "15 3 * * *")

    def test_unsupported_returns_none(self):
        self.assertIsNone(s2r.oncalendar_to_cron("*-*-1/2 03:00"))


class TestEndToEnd(unittest.TestCase):
    def setUp(self):
        self.files = {
            "/usr/lib/systemd/system/dbus.service": (
                "[Unit]\nDescription=Bus\n[Service]\n"
                "ExecStart=/usr/bin/dbus-daemon --system --systemd-activation\n"
                "Restart=on-failure\n[Install]\nWantedBy=multi-user.target\n"
            ),
            "/usr/lib/systemd/system/foo.service": (
                "[Unit]\nDescription=Foo\nAfter=dbus.service\nRequires=dbus.service\n"
                "ConditionPathExists=/etc/foo.conf\n"
                "[Service]\nType=simple\nExecStart=/usr/bin/foo --run\n"
                "ExecStop=/usr/bin/foo --stop\nRestart=always\nUser=foo\n"
                "[Install]\nWantedBy=multi-user.target\n"
            ),
            "/etc/systemd/system/multi-user.target.wants/dbus.service":
                "-> /usr/lib/systemd/system/dbus.service",
            "/etc/systemd/system/multi-user.target.wants/foo.service":
                "-> /usr/lib/systemd/system/foo.service",
        }
        self.root = make_root(self.files)
        self.out = tempfile.mkdtemp(prefix="s2r-out-")

    def tearDown(self):
        shutil.rmtree(self.root)
        shutil.rmtree(self.out)

    def generate(self):
        code, text = run_tool(["--root", self.root, "--out", self.out])
        self.assertEqual(code, 0, text)
        return {name: open(os.path.join(self.out, name)).read()
                for name in os.listdir(self.out)}

    def test_basic_generation(self):
        files = self.generate()
        foo = [v for k, v in files.items() if k.endswith("-foo")][0]
        self.assertIn("# TUX-Restart: always", foo)
        self.assertIn("exec setpriv --reuid=foo --clear-groups /usr/bin/foo --run", foo)
        self.assertIn("/usr/bin/foo --stop", foo)      # ExecStop 进 stop 分支
        self.assertIn("[ -e /etc/foo.conf ] || exit 0", foo)
        self.assertIn("# TUX-Requires:", foo)

    def test_dbus_quirk(self):
        files = self.generate()
        dbus = [v for k, v in files.items() if k.endswith("-dbus")][0]
        exec_lines = [l for l in dbus.splitlines() if l.startswith("exec ")]
        self.assertTrue(exec_lines)
        self.assertNotIn("--systemd-activation", exec_lines[0])  # systemd 专有参数要丢掉
        self.assertIn("--nofork", exec_lines[0])

    def test_dependency_must_be_earlier(self):
        files = self.generate()
        names = sorted(files)
        dbus = [n for n in names if n.endswith("-dbus")][0]
        foo = [n for n in names if n.endswith("-foo")][0]
        self.assertLess(dbus, foo)
        self.assertIn(dbus.split("-")[0], files[foo])    # TUX-Requires 指向前者

    def test_no_file_without_out(self):
        code, text = run_tool(["--root", self.root, "--dry-run"])
        self.assertEqual(code, 0)
        self.assertIn("dry-run", text)


class TestConditionsAndConflicts(unittest.TestCase):
    def test_networkmanager_wins(self):
        root = make_root({
            "/usr/lib/systemd/system/NetworkManager.service":
                "[Service]\nExecStart=/usr/sbin/NetworkManager\n",
            "/usr/lib/systemd/system/networking.service":
                "[Service]\nType=oneshot\nExecStart=/sbin/ifup -a\n",
            "/etc/systemd/system/multi-user.target.wants/NetworkManager.service":
                "-> /usr/lib/systemd/system/NetworkManager.service",
            "/etc/systemd/system/multi-user.target.wants/networking.service":
                "-> /usr/lib/systemd/system/networking.service",
        })
        out = tempfile.mkdtemp()
        code, text = run_tool(["--root", root, "--out", out, "-v"])
        self.assertEqual(code, 0)
        generated = os.listdir(out)
        self.assertTrue(any(n.endswith("-NetworkManager") for n in generated))
        self.assertFalse(any(n.endswith("-networking") for n in generated))
        self.assertIn("networking.service", text)
        shutil.rmtree(root)
        shutil.rmtree(out)

    def test_condition_guards(self):
        root = make_root({
            "/usr/lib/systemd/system/x.service": (
                "[Unit]\nConditionVirtualization=no\nConditionSecurity=apparmor\n"
                "[Service]\nType=oneshot\nExecStart=/bin/true\n"),
            "/etc/systemd/system/multi-user.target.wants/x.service":
                "-> /usr/lib/systemd/system/x.service",
        })
        out = tempfile.mkdtemp()
        run_tool(["--root", root, "--out", out])
        body = open(os.path.join(out, os.listdir(out)[0])).read()
        self.assertIn("systemd-detect-virt", body)
        self.assertIn("/sys/kernel/security/apparmor", body)
        shutil.rmtree(root)
        shutil.rmtree(out)


class TestMissingBinary(unittest.TestCase):
    def test_warns_when_binary_absent(self):
        root = make_root({
            "/usr/lib/systemd/system/nobin.service":
                "[Service]\nExecStart=/opt/nope/bin/nothing --x\n",
            "/etc/systemd/system/multi-user.target.wants/nobin.service":
                "-> /usr/lib/systemd/system/nobin.service",
        })
        out = tempfile.mkdtemp()
        code, text = run_tool(["--root", root, "--out", out])
        self.assertEqual(code, 0)
        self.assertIn("不存在", text)
        shutil.rmtree(root)
        shutil.rmtree(out)


class TestMaskedAndMissing(unittest.TestCase):
    def test_masked_unit_is_skipped(self):
        root = make_root({
            "/usr/lib/systemd/system/yes.service":
                "[Service]\nExecStart=/bin/true\n",
            "/etc/systemd/system/yes.service": "-> /dev/null",
            "/etc/systemd/system/multi-user.target.wants/yes.service":
                "-> /usr/lib/systemd/system/yes.service",
        })
        out = tempfile.mkdtemp()
        code, text = run_tool(["--root", root, "--out", out, "-v"])
        self.assertEqual(os.listdir(out), [])
        self.assertIn("mask", text)
        shutil.rmtree(root)
        shutil.rmtree(out)

    def test_missing_execstart_is_skipped(self):
        root = make_root({
            "/usr/lib/systemd/system/empty.service": "[Unit]\nDescription=x\n",
            "/etc/systemd/system/multi-user.target.wants/empty.service":
                "-> /usr/lib/systemd/system/empty.service",
        })
        out = tempfile.mkdtemp()
        code, text = run_tool(["--root", root, "--out", out, "-v"])
        self.assertEqual(os.listdir(out), [])
        self.assertIn("ExecStart", text)
        shutil.rmtree(root)
        shutil.rmtree(out)


if __name__ == "__main__":
    unittest.main()
