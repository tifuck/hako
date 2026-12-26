"""Offline checks for installation and release scripts; no script is run."""
from pathlib import Path
import shlex
import unittest


SCRIPTS = Path(__file__).resolve().parent
PUBLISH = SCRIPTS / "publish.sh"


class Install(unittest.TestCase):
    def test_source_build_uses_the_selected_target(self):
        source = (SCRIPTS / "install-user.sh").read_text()
        self.assertIn('BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release"', source)

    def test_only_unmanaged_rules_are_installed_in_etc(self):
        source = (SCRIPTS / "fix-hidraw-perms.sh").read_text()
        self.assertIn('packaged=/usr/lib/udev/rules.d/70-hako.rules', source)
        packaged, unmanaged = source.split('if [ -f "$packaged" ]; then')[1].split('\nelse\n')
        self.assertNotIn('sudo install', packaged)
        self.assertIn('exit 1', packaged)
        self.assertIn('sudo install', unmanaged.split('\nfi\n')[0])

    def test_upgrade_reports_failures_without_starting_stopped_daemons(self):
        source = (SCRIPTS.parent / "packaging/deb/postinst").read_text()
        self.assertIn('for_users try-restart hakod.service', source)
        self.assertNotIn('for_users restart ', source)
        self.assertRegex(source, r'systemctl --user -M .*\|\|\s+echo .*>&2')


@unittest.skipUnless(PUBLISH.exists(), "maintainer script excluded from public exports")
class Publish(unittest.TestCase):
    def test_bump_does_not_commit_other_staged_files(self):
        commit = next(line for line in PUBLISH.read_text().splitlines() if 'commit -q -m "Release v' in line)
        self.assertEqual(shlex.split(commit)[-3:], ['--', 'Cargo.toml', 'Cargo.lock'])

    def test_recovery_requires_both_distinct_workflows(self):
        source = PUBLISH.read_text()
        self.assertIn('gh_wait "$SHA" CI Release', source)
        self.assertIn('gh_wait "$pushed" CI Release', source)
        self.assertIn('python3 - "$remote" "$@"', source)
        # Evaluate only the two pure predicates, never the GitHub API or git.
        predicate = '\n'.join(line.strip() for line in source.splitlines()
                              if line.strip().startswith(('missing = ', 'done = ')))
        for names, expected in [(['CI'], False), (['CI', 'CI'], False),
                                (['Release'], False), (['CI', 'Release'], True)]:
            runs = [{'name': name, 'status': 'completed'} for name in names]
            scope = {'required': ['CI', 'Release'], 'runs': runs, '__builtins__': {'set': set, 'all': all}}
            exec(predicate, scope)
            self.assertEqual(scope['done'], expected)


if __name__ == '__main__':
    unittest.main()
