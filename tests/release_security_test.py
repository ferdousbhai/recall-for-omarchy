#!/usr/bin/env python3
"""Verify release supply-chain controls: SHA-pinned GitHub Actions, verified Arch bootstraps, and attested packages."""
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / '.github/workflows'
PINNED_KEYS = (
    ('archlinux-release.asc', '3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C'),
    ('archlinuxarm-build.asc', '68B3537F39A313B3E574D06777193F152BDBE6A6'),
)


def executable(path: Path, body: str) -> None:
    path.write_text('#!/usr/bin/env bash\nset -euo pipefail\n' + body)
    path.chmod(0o755)


def throwaway_key(test: unittest.TestCase):
    home = tempfile.mkdtemp(prefix='recall-gpg-')
    os.chmod(home, 0o700)
    env = dict(os.environ, GNUPGHOME=home)
    test.addCleanup(shutil.rmtree, home, ignore_errors=True)
    test.addCleanup(subprocess.run, ['gpgconf', '--kill', 'all'], env=env, capture_output=True)
    subprocess.run(
        ['gpg', '--batch', '--quiet', '--passphrase', '', '--quick-generate-key', 'Recall test <test@example.invalid>', 'ed25519', 'sign', 'never'],
        env=env,
        check=True,
        capture_output=True,
    )
    listing = subprocess.check_output(['gpg', '--batch', '--with-colons', '--list-secret-keys'], env=env, text=True, stderr=subprocess.DEVNULL)
    fingerprint = next(line.split(':')[9] for line in listing.splitlines() if line.startswith('fpr:'))
    return home, fingerprint, env


class WorkflowPinningTests(unittest.TestCase):
    def test_every_workflow_action_is_pinned_to_a_40_hex_commit_sha(self):
        files = sorted(WORKFLOWS.glob('*.yml'))
        self.assertGreaterEqual(len(files), 4, 'expected all repository workflows')
        pinned_re = re.compile(r'^\s*(?:-\s*)?uses:\s+[A-Za-z0-9._/-]+@[0-9a-f]{40}\s+#\s+\S+$')
        seen = 0
        for workflow in files:
            for lineno, line in enumerate(workflow.read_text().splitlines(), 1):
                stripped = line.lstrip()
                if stripped.startswith('#'):
                    continue
                if re.match(r'^(?:-\s*)?uses:\s+', stripped):
                    seen += 1
                    self.assertRegex(
                        line,
                        pinned_re,
                        f'{workflow.name}:{lineno} must pin Actions to a 40-hex commit SHA with a version comment',
                    )
        self.assertGreaterEqual(seen, 10, 'expected workflow Action references to be checked')

    def test_packages_workflow_attests_provenance_and_avoids_tag_caches(self):
        text = (WORKFLOWS / 'packages.yml').read_text()
        self.assertIn('id-token: write', text)
        self.assertIn('attestations: write', text)
        self.assertIn('actions/attest-build-provenance@', text)
        self.assertIn('subject-path: dist/${{ matrix.arch }}/*.pkg.tar.zst', text)
        self.assertLess(
            text.index('actions/attest-build-provenance@'),
            text.index('actions/upload-artifact@'),
            'packages must be attested before artifact upload',
        )
        # If packages.yml has a cache step, tag builds must never restore or save a cache.
        if 'actions/cache@' in text:
            self.assertIn("if: github.ref_type != 'tag'", text)
            self.assertLess(
                text.index("if: github.ref_type != 'tag'"),
                text.index('actions/cache@'),
            )

    def test_release_collects_and_verifies_before_signing(self):
        release = (ROOT / 'bin/release').read_text()
        self.assertIn('bin/collect-packages "$artifacts" "$source_commit" "$tag" dist/release "$version-$pkgrel"', release)
        self.assertLess(
            release.index('bin/collect-packages'),
            release.index('--detach-sign'),
            'bin/release must validate packages and attestations before GPG-signing',
        )


@unittest.skipUnless(shutil.which('gpg'), 'gpg is not installed')
class BootstrapVerificationTests(unittest.TestCase):
    def test_pinned_keys_match_readme_and_arch_run(self):
        arch_run = (ROOT / 'bin/arch-run').read_text()
        readme = (ROOT / 'packaging/keys/README.md').read_text()
        for filename, fingerprint in PINNED_KEYS:
            key_path = ROOT / 'packaging/keys' / filename
            self.assertTrue(key_path.is_file(), f'missing pinned key {key_path}')
            self.assertIn(f'key=packaging/keys/{filename} fingerprint={fingerprint}', arch_run)
            self.assertIn(f'`{filename}`', readme)
            self.assertIn(f'`{fingerprint}`', readme)
            with tempfile.TemporaryDirectory() as home:
                os.chmod(home, 0o700)
                try:
                    out = subprocess.check_output(
                        ['gpg', '--homedir', home, '--batch', '--with-colons', '--show-keys', str(key_path)],
                        text=True,
                        stderr=subprocess.DEVNULL,
                    )
                finally:
                    subprocess.run(['gpgconf', '--homedir', home, '--kill', 'all'], capture_output=True)
            primaries = []
            want = False
            for line in out.splitlines():
                parts = line.split(':')
                if parts[0] == 'pub':
                    want = True
                elif parts[0] == 'fpr' and want:
                    primaries.append(parts[9])
                    want = False
            self.assertEqual(primaries, [fingerprint], f'{filename} must hold only {fingerprint}')

        verify_idx = arch_run.index('bin/verify-bootstrap "$work/root.tar" "$work/root.tar.sig" "$key" "$fingerprint"')
        extract_idx = arch_run.index('tar --extract')
        self.assertLess(verify_idx, extract_idx, 'bin/arch-run must verify the bootstrap tarball before extracting it')

    def test_only_a_good_signature_by_the_pinned_key_passes(self):
        _, fingerprint, env = throwaway_key(self)
        _, other, other_env = throwaway_key(self)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / 'root.tar').write_bytes(b'a root tarball\n' * 100)
            for name, key, key_env in (('pinned', fingerprint, env), ('other', other, other_env)):
                subprocess.run(
                    ['gpg', '--batch', '--local-user', key, '--output', str(root / f'{name}.sig'), '--detach-sign', str(root / 'root.tar')],
                    env=key_env,
                    check=True,
                )
                (root / f'{name}.asc').write_bytes(subprocess.check_output(['gpg', '--batch', '--armor', '--export', key], env=key_env))
            (root / 'both.asc').write_bytes((root / 'pinned.asc').read_bytes() + (root / 'other.asc').read_bytes())
            (root / 'tampered.tar').write_bytes(b'a root tarball\n' * 99 + b'and something else\n')
            (root / 'empty.sig').touch()
            clean = {k: v for k, v in os.environ.items() if k != 'GNUPGHOME'}
            clean['HOME'] = str(root / 'home')

            def verify(tarball, signature, key, pin):
                return subprocess.run(
                    ['bash', str(ROOT / 'bin/verify-bootstrap'), str(root / tarball), str(root / signature), str(root / key), pin],
                    env=clean,
                    capture_output=True,
                    text=True,
                )

            good = verify('root.tar', 'pinned.sig', 'pinned.asc', fingerprint)
            self.assertEqual(good.returncode, 0, good.stderr)
            self.assertIn(f'is signed by {fingerprint}', good.stdout)
            self.assertFalse((root / 'home').exists(), 'must not touch HOME')
            for refused in (
                verify('tampered.tar', 'pinned.sig', 'pinned.asc', fingerprint),
                verify('root.tar', 'other.sig', 'pinned.asc', fingerprint),
                verify('root.tar', 'other.sig', 'other.asc', fingerprint),
                verify('root.tar', 'other.sig', 'both.asc', fingerprint),
                verify('root.tar', 'pinned.sig', 'pinned.asc', other),
                verify('root.tar', 'empty.sig', 'pinned.asc', fingerprint),
                verify('root.tar', 'missing.sig', 'pinned.asc', fingerprint),
            ):
                self.assertNotEqual(refused.returncode, 0, refused.stdout)
                self.assertNotIn('Verified', refused.stdout)
                self.assertIn('packaging/keys/README.md', refused.stderr)


class CollectPackagesTests(unittest.TestCase):
    COMMIT = 'a' * 40
    TAG = 'v0.8.0'
    VERSION = '0.8.0-1'

    def make_package(self, directory: Path, pkgname: str, pkgver: str, arch: str, filename: str | None = None) -> Path:
        directory.mkdir(parents=True, exist_ok=True)
        meta = f'pkgname = {pkgname}\npkgver = {pkgver}\narch = {arch}\n'
        archive = directory / (filename or f'{pkgname}-{pkgver}-{arch}.pkg.tar.zst')
        if shutil.which('bsdtar'):
            pkginfo = directory / '.PKGINFO'
            pkginfo.write_text(meta)
            subprocess.run(['bsdtar', '--zstd', '-cf', str(archive), '-C', str(directory), '.PKGINFO'], check=True)
            pkginfo.unlink()
        else:
            archive.write_text(meta)
        return archive

    def run_collect(self, fail_arch: str | None = None, wrong_commit_arch: str | None = None, wrong_arch_meta: bool = False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifacts = root / 'artifacts'
            out = root / 'out'
            log = root / 'gh.log'
            stub_bin = root / 'bin'
            stub_bin.mkdir()
            if not shutil.which('bsdtar'):
                # Minimal fallback for CI runners without libarchive-tools: real Arch hosts use bsdtar above.
                executable(stub_bin / 'bsdtar', '[[ ${1:-} == -xOf && ${3:-} == .PKGINFO ]] && cat "$2"\n')
            executable(
                stub_bin / 'gh',
                'printf "%s\\n" "$*" >> "$GH_LOG"\n'
                'if [[ ${1:-} == attestation && ${2:-} == verify ]]; then\n'
                '  if [[ -n ${FAIL_ARCH:-} && ${3:-} == *"-${FAIL_ARCH}.pkg.tar.zst" ]]; then exit 1; fi\n'
                '  exit 0\n'
                'fi\n'
                'exit 2\n',
            )
            for arch in ('x86_64', 'aarch64'):
                pkg_dir = artifacts / f'recall-for-omarchy-{arch}'
                meta_arch = 'x86_64' if (wrong_arch_meta and arch == 'aarch64') else arch
                self.make_package(pkg_dir, 'recall-for-omarchy', self.VERSION, meta_arch, f'recall-for-omarchy-{self.VERSION}-{arch}.pkg.tar.zst')
                commit_val = 'b' * 40 if wrong_commit_arch == arch else self.COMMIT
                (pkg_dir / 'source-commit.txt').write_text(commit_val + '\n')

            env = dict(os.environ, PATH=f'{stub_bin}:{os.environ["PATH"]}', GH_LOG=str(log))
            if fail_arch:
                env['FAIL_ARCH'] = fail_arch
            result = subprocess.run(
                ['bash', str(ROOT / 'bin/collect-packages'), str(artifacts), self.COMMIT, self.TAG, str(out), self.VERSION],
                env=env,
                capture_output=True,
                text=True,
            )
            calls = log.read_text().splitlines() if log.exists() else []
            copied = sorted(p.name for p in out.iterdir()) if out.exists() else []
            return result, calls, copied

    def test_verifies_provenance_for_both_architectures_before_copying(self):
        result, calls, copied = self.run_collect()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            copied,
            [
                f'recall-for-omarchy-{self.VERSION}-aarch64.pkg.tar.zst',
                f'recall-for-omarchy-{self.VERSION}-x86_64.pkg.tar.zst',
            ],
        )
        self.assertEqual(len(calls), 2)
        for arch, call in zip(('x86_64', 'aarch64'), calls):
            self.assertRegex(
                call,
                rf'^attestation verify \S+/recall-for-omarchy-{re.escape(self.VERSION)}-{arch}\.pkg\.tar\.zst '
                rf'--repo ferdousbhai/recall-for-omarchy '
                rf'--signer-workflow ferdousbhai/recall-for-omarchy/\.github/workflows/packages\.yml '
                rf'--signer-digest {self.COMMIT} '
                rf'--source-ref refs/tags/{re.escape(self.TAG)} '
                rf'--source-digest {self.COMMIT} '
                rf'--deny-self-hosted-runners$',
            )

    def test_unattested_aarch64_package_fails_and_copies_nothing(self):
        result, _, copied = self.run_collect(fail_arch='aarch64')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('recall-for-omarchy-aarch64 has no attested provenance', result.stderr)
        self.assertEqual(copied, [])

    def test_unattested_x86_64_package_fails_and_copies_nothing(self):
        result, _, copied = self.run_collect(fail_arch='x86_64')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('recall-for-omarchy-x86_64 has no attested provenance', result.stderr)
        self.assertEqual(copied, [])

    def test_wrong_source_commit_or_arch_metadata_copies_nothing(self):
        res_commit, _, copied_commit = self.run_collect(wrong_commit_arch='aarch64')
        self.assertNotEqual(res_commit.returncode, 0)
        self.assertEqual(copied_commit, [])

        res_arch, _, copied_arch = self.run_collect(wrong_arch_meta=True)
        self.assertNotEqual(res_arch.returncode, 0)
        self.assertEqual(copied_arch, [])


if __name__ == '__main__':
    unittest.main()
