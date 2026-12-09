import hashlib
from http.client import IncompleteRead
import importlib.util
import json
import os
import pathlib
import subprocess
import tempfile
import unittest
from unittest.mock import DEFAULT, patch

path = pathlib.Path(__file__).resolve().parents[1] / "scripts/release/publish.py"
spec = importlib.util.spec_from_file_location("release", path)
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class ReleaseTests(unittest.TestCase):
    def check_jobs(self, pages):
        with patch.dict(os.environ, {"GITHUB_RUN_ID": "40772040230", "GITHUB_RUN_ATTEMPT": "2",
                                     "GITHUB_JOB": "publish"}), \
             patch.object(release, "run", return_value=json.dumps(pages)) as gh:
            release.check_jobs()
        gh.assert_called_once_with("gh", "api", "--paginate", "--slurp",
                                   "repos/{owner}/{repo}/actions/runs/40772040230/attempts/2/jobs?per_page=100")

    def test_cancelled_matrix_leg_blocks_publication(self):
        jobs = [{"name": "Build and test 26 on macos-26", "status": "completed", "conclusion": "cancelled"},
                {"name": "CI OK", "status": "completed", "conclusion": "success"},
                {"name": "publish", "status": "in_progress", "conclusion": None}]
        with self.assertRaisesRegex(ValueError, "Build and test 26 on macos-26.*cancelled.*completed"):
            self.check_jobs([{"jobs": jobs}])

    def test_success_and_skipped_jobs_allow_publication(self):
        self.check_jobs([{"jobs": [{"name": "build", "status": "completed", "conclusion": "success"},
                                  {"name": "other platform", "status": "completed", "conclusion": "skipped"},
                                  {"name": "publish", "status": "in_progress", "conclusion": None}]}])

    def test_the_current_publish_job_is_excluded(self):
        self.check_jobs([{"jobs": [{"name": "build", "status": "completed", "conclusion": "success"},
                                  {"name": "publish", "status": "in_progress", "conclusion": None}]}])

    def test_completed_failed_job_with_the_current_name_is_not_excluded(self):
        jobs = [{"name": "publish", "status": "completed", "conclusion": "failure"},
                {"name": "publish", "status": "in_progress", "conclusion": None}]
        with self.assertRaisesRegex(ValueError, r"publish: failure \(completed\)"):
            self.check_jobs([{"jobs": jobs}])

    def test_job_check_requires_exactly_one_current_job(self):
        current = {"name": "publish", "status": "in_progress", "conclusion": None}
        for label, jobs in (
                ("empty", []),
                ("renamed", [{"name": "Release publisher", "status": "in_progress", "conclusion": None}]),
                ("completed", [{"name": "publish", "status": "completed", "conclusion": "success"}]),
                ("ambiguous", [current, current])):
            with self.subTest(case=label), self.assertRaisesRegex(ValueError, "Expected exactly one in-progress job"):
                self.check_jobs([{"jobs": jobs}])

    def test_job_check_reads_every_page_and_lists_every_bad_job(self):
        pages = [{"jobs": [{"name": "build", "status": "completed", "conclusion": "success"},
                           {"name": "failed test", "status": "completed", "conclusion": "failure"}]},
                 {"jobs": [{"name": "queued test", "status": "queued", "conclusion": None},
                           {"name": "publish", "status": "in_progress", "conclusion": None}]}]
        with self.assertRaises(ValueError) as raised:
            self.check_jobs(pages)
        self.assertIn("failed test: failure (completed)", str(raised.exception))
        self.assertIn("queued test: None (queued)", str(raised.exception))
        self.assertNotIn("publish: ", str(raised.exception))

    def plan(self, tag="v0.1.10", cargo="0.1.10", on_main=True, runs=None):
        if runs is None:
            runs = [{"path": workflow, "status": "completed", "conclusion": "success"} for workflow in release.CI]
        with tempfile.TemporaryDirectory() as directory:
            git = ["git", "-C", directory]
            subprocess.run([*git, "init", "-q"], check=True)

            def commit():
                subprocess.run([*git, "add", "."], check=True)
                subprocess.run([*git, "-c", "user.name=Release Test", "-c", "user.email=release@example.invalid",
                                "commit", "--allow-empty", "-qm", "test"], check=True)
                return subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()

            pathlib.Path(directory, "Cargo.toml").write_text(f'[package]\nname = "amesh"\nversion = "{cargo}"\n')
            main = commit()
            self.sha = main if on_main else commit()
            subprocess.run([*git, "update-ref", "refs/remotes/origin/main", main], check=True)
            self.gh_calls = []
            real_run = release.run

            def run(*args):
                if args[0] != "gh":
                    return real_run(*args)
                self.gh_calls.append(args)
                return json.dumps([{"total_count": len(runs), "workflow_runs": runs}])

            previous_directory = pathlib.Path.cwd()
            try:
                os.chdir(directory)
                with patch.object(release, "run", side_effect=run):
                    return release.plan_release(tag, self.sha)
            finally:
                os.chdir(previous_directory)

    def test_matching_tag_on_main_with_green_ci_plans(self):
        self.assertEqual(self.plan(), "v0.1.10")
        self.assertEqual(self.gh_calls, [("gh", "api", "--paginate", "--slurp",
                                          f"repos/{{owner}}/{{repo}}/actions/runs?head_sha={self.sha}"
                                          "&branch=main&event=push&per_page=100")])
        green = [{"path": workflow, "status": "completed", "conclusion": "success"} for workflow in release.CI]
        other = {"path": ".github/workflows/release-notes.yml", "status": "completed", "conclusion": "failure"}
        self.assertEqual(self.plan(runs=[*green, other]), "v0.1.10")

    def test_tag_must_match_cargo_version(self):
        for tag, cargo in (("v0.1.11", "0.1.10"), ("v0.1.10", "0.1.10-rc.1"), ("v0.1.10-rc.1", "0.1.10")):
            with self.subTest(tag=tag, cargo=cargo), self.assertRaisesRegex(ValueError, "does not match Cargo.toml"):
                self.plan(tag, cargo)
        with self.subTest(tag="v0.1.10-dev"), self.assertRaisesRegex(ValueError, "Invalid amesh tag"):
            self.plan("v0.1.10-dev", "0.1.10-dev")

    def test_tag_must_point_to_main(self):
        with self.assertRaisesRegex(ValueError, "not on main"):
            self.plan(on_main=False)

    def test_ci_on_main_must_be_green(self):
        green = {"status": "completed", "conclusion": "success"}
        ci, unix, windows = release.CI
        for label, runs in (
                ("failed", [{"path": ci, **green}, {"path": unix, "status": "completed", "conclusion": "failure"},
                            {"path": windows, **green}]),
                ("running", [{"path": ci, **green}, {"path": unix, **green},
                             {"path": windows, "status": "in_progress", "conclusion": None}]),
                ("missing", [{"path": ci, **green}, {"path": unix, **green}]),
                ("one of two runs cancelled", [{"path": ci, **green}, {"path": ci, "status": "completed",
                                                                        "conclusion": "cancelled"},
                                               {"path": unix, **green}, {"path": windows, **green}])):
            with self.subTest(case=label), self.assertRaisesRegex(ValueError, "CI on main is not green"):
                self.plan(runs=runs)

    def test_versions_follow_the_shared_order(self):
        vectors = json.loads((pathlib.Path(__file__).parent / "fixtures/release_versions.json").read_text())
        ordered = vectors["ascending"]
        for lower, higher in zip(ordered, ordered[1:]):
            with self.subTest(lower=lower, higher=higher):
                self.assertLess(release.version(f"v{lower}"), release.version(f"v{higher}"))
        for value in ordered:
            with self.subTest(equal=value):
                self.assertEqual(release.version(f"v{value}"), release.version(f"v{value}"))
        for value in vectors["invalid"]:
            with self.subTest(invalid=value):
                with self.assertRaisesRegex(ValueError, "Invalid amesh tag"):
                    release.version(f"v{value}")

    def test_a_prerelease_never_takes_latest(self):
        self.assertFalse(release.new_latest("v0.1.12-rc.1", "v0.1.11"))
        self.assertFalse(release.new_latest("v0.1.12-rc.1", None))
        self.assertTrue(release.new_latest("v0.1.12", "v0.1.11"))
        self.assertTrue(release.new_latest("v0.1.12", None))

    def test_late_release_does_not_take_latest(self):
        self.assertFalse(release.new_latest("v0.1.99", "v0.1.100"))
        self.assertTrue(release.new_latest("v0.1.100", "v0.1.99"))
        self.assertTrue(release.new_latest("v0.1.12345678901234567890", "v0.1.99"))

    def test_interrupted_notes_use_the_original_commit_subjects(self):
        with patch.dict(os.environ, {"DEEPSEEK_API_KEY": "test"}), \
             patch.object(release, "run", return_value=f"{'b' * 40}\tfix: restore setup"), \
             patch.object(release.urllib.request, "urlopen", side_effect=IncompleteRead(b"")):
            body = release.notes("a" * 40, "b" * 40)
        self.assertEqual(body, ("- fix: restore setup", ""))

    def test_first_release_summarizes_history_in_separate_languages(self):
        sha = "b" * 40
        model = json.dumps({"summary": {
            "en": "This release makes amesh easier to install and set up.",
            "zh": "此版本简化了 amesh 的安装和配置。",
        }, "changes": [
            {"en": "Add binary installation.", "zh": "新增二进制安装。", "commits": [sha]},
            {"en": "Improve setup.", "zh": "改进初始化。", "commits": []},
        ]})
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "run", return_value=f"{sha}\tfeat: add installer") as git, \
             patch.object(release, "deepseek", return_value=model) as summarize:
            body = release.release_body([], "v0.1.1", sha)
        git.assert_called_once_with("git", "log", "--no-merges", "--format=%H%x09%s", sha)
        summarize.assert_called_once()
        self.assertIn(f"{sha}\tfeat: add installer", summarize.call_args.args[0])
        english, chinese = body.split("\n\n---\n\n", 1)
        self.assertTrue(english.startswith("This release makes amesh easier to install and set up.\n\n- "))
        self.assertTrue(chinese.startswith("此版本简化了 amesh 的安装和配置。\n\n- "))
        link = f"[`{sha[:7]}`](https://github.com/tlhc/amesh/commit/{sha})"
        self.assertIn(f"- Add binary installation. ({link})\n- Improve setup.", english)
        self.assertIn(f"- 新增二进制安装。 ({link})\n- 改进初始化。", chinese)
        command = "curl -fsSL https://github.com/tlhc/amesh/releases/latest/download/install.sh | sh"
        for section, label, last_item, details, other_label in (
            (english, "**Install**", "- Improve setup.", "Existing Cargo installs", "**安装**"),
            (chinese, "**安装**", "- 改进初始化。", "已有 Cargo 安装", "**Install**"),
        ):
            with self.subTest(label=label):
                self.assertIn(f"{last_item}\n\n{label}\n\n```sh\n{command}\n```", section)
                self.assertIn(details, section)
                self.assertNotIn(other_label, section)
        self.assertNotIn("## Install / 安装", body)
        self.assertNotIn("First binary release", body)

    def test_first_release_falls_back_to_only_commit_titles(self):
        sha = "b" * 40
        log = f"{sha}\tfeat: add installer\n{'a' * 40}\tfix: restore setup"
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "run", return_value=log), \
             patch.object(release, "deepseek", return_value="") as summarize:
            body = release.release_body([], "v0.1.1", sha)
        summarize.assert_called_once()
        self.assertEqual(body.split("\n\n**Install**", 1)[0],
                         "- feat: add installer\n- fix: restore setup")
        self.assertIn("\n\n---\n\n**安装**\n\n", body)
        self.assertNotIn("<!--", body)

    def test_model_cannot_reference_a_commit_outside_the_release(self):
        sha = "b" * 40
        model = json.dumps({
            "summary": {"en": "This release improves setup.", "zh": "此版本改进了初始化。"},
            "changes": [{"en": "Fix setup.", "zh": "修复初始化。", "commits": ["c" * 40]}],
        })
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "run", return_value=f"{sha}\tfix: setup"), \
             patch.object(release, "deepseek", return_value=model):
            body = release.notes("a" * 40, sha)
        self.assertEqual(body, ("- fix: setup", ""))

    def test_model_notes_require_a_commit_citation(self):
        sha = "b" * 40
        cases = {
            "no citations": {
                "summary": {"en": "Setup is easier.", "zh": "配置更简单了。"},
                "changes": [{"en": "Fix setup.", "zh": "修复初始化。", "commits": []}],
            },
            "echoed prompt": {
                "summary": {"en": "English summary", "zh": "简体中文摘要"},
                "changes": [{"en": "English sentence", "zh": "简体中文句子", "commits": []}],
            },
        }
        for case, response in cases.items():
            with self.subTest(case=case), \
                 patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
                 patch.object(release, "run", return_value=f"{sha}\tfix: setup"), \
                 patch.object(release, "deepseek", return_value=json.dumps(response)):
                self.assertEqual(release.notes("a" * 40, sha), ("- fix: setup", ""))

    def test_model_prose_cannot_add_unverified_references(self):
        sha = "b" * 40
        cases = (
            ("summary", "en", "See [the docs](/other/project)."),
            ("summary", "zh", "请访问 https://example.com。"),
            ("item", "zh", "新增安装器 <img src=/image.png>。"),
            ("item", "en", "Fixed deadbeefcafe1."),
            ("item", "en", "Fixed #12."),
            ("item", "en", "Fixed GH-12."),
        )
        for field, language, prose in cases:
            with self.subTest(field=field, prose=prose):
                summary = {"en": "This release improves setup.", "zh": "此版本改进了初始化。"}
                item = {"en": "Fix setup.", "zh": "修复初始化。", "commits": [sha]}
                (summary if field == "summary" else item)[language] = prose
                model = json.dumps({"summary": summary, "changes": [item]})
                with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
                     patch.object(release, "run", return_value=f"{sha}\tfix: setup"), \
                     patch.object(release, "deepseek", return_value=model):
                    body = release.notes("a" * 40, sha)
                self.assertEqual(body, ("- fix: setup", ""))

    def test_refresh_changes_only_the_existing_published_release_body(self):
        sha = "b" * 40
        first = {"id": 7, "tag_name": "v0.1.1", "draft": False, "prerelease": False, "body": "Old notes"}
        with patch.object(release, "releases", return_value=[first]), \
             patch.object(release, "tag_target", return_value=sha), \
             patch.object(release, "release_body", return_value="New notes") as body, \
             patch.object(release, "api", return_value=first) as api:
            release.backfill("v0.1.1")
        body.assert_called_once_with([first], "v0.1.1", sha, require_summary=True, windows=False)
        api.assert_called_with("releases/7", "PATCH", body="New notes")

    def test_release_notes_offer_the_windows_installer_only_when_the_release_has_it(self):
        sha = "b" * 40
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "notes", return_value=("Summary.", "摘要。")):
            with_zip = release.release_body([], "v0.2.0", sha, windows=True)
            without = release.release_body([], "v0.1.11", sha)
        english, chinese = with_zip.split("\n\n---\n\n", 1)
        for section, scope in ((english, "Linux and macOS:"), (chinese, "Linux 和 macOS：")):
            with self.subTest(scope=scope):
                self.assertIn(f"{scope}\n\n```sh\n", section)
                self.assertIn('```powershell\npowershell -NoProfile -ExecutionPolicy Bypass -c '
                              '"irm https://github.com/tlhc/amesh/releases/latest/download/install.ps1 | iex"\n```',
                              section)
                self.assertIn("Windows 10 1803", section)
        self.assertNotIn("Windows", without)

    def test_backfill_reads_windows_support_from_the_release_assets(self):
        sha = "b" * 40
        for name, windows in (("amesh-v0.1.11-linux-x86_64.tar.gz", False),
                              ("amesh-v0.1.11-windows-x86_64.zip", True)):
            entry = {"id": 7, "tag_name": "v0.1.11", "draft": False, "prerelease": False,
                     "body": "Old notes", "assets": [{"name": name}]}
            with self.subTest(windows=windows), \
                 patch.object(release, "releases", return_value=[entry]), \
                 patch.object(release, "tag_target", return_value=sha), \
                 patch.object(release, "release_body", return_value="New notes") as body, \
                 patch.object(release, "api", return_value=entry):
                release.backfill("v0.1.11")
                body.assert_called_once_with([entry], "v0.1.11", sha, require_summary=True,
                                             windows=windows)

    def test_failed_refresh_preserves_the_published_release_body(self):
        sha = "b" * 40
        first = {"id": 7, "tag_name": "v0.1.1", "draft": False, "prerelease": False, "body": "Old notes"}
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "releases", return_value=[first]), \
             patch.object(release, "tag_target", return_value=sha), \
             patch.object(release, "run", return_value=f"{sha}\tfix: setup"), \
             patch.object(release, "deepseek", return_value=""), \
             patch.object(release, "api", return_value=first) as api:
            with self.assertRaisesRegex(ValueError, "Could not regenerate release notes"):
                release.backfill("v0.1.1")
        api.assert_not_called()

    def test_release_links_to_the_same_commit_range_as_its_notes(self):
        base, sha = "a" * 40, "b" * 40
        previous = {"tag_name": "v0.1.99", "draft": False, "prerelease": False}
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "run", return_value=base), \
             patch.object(release.subprocess, "run") as git, \
             patch.object(release, "notes", return_value=("Notes", "说明")) as notes:
            git.return_value.returncode = 0
            body = release.release_body([previous], "v0.1.100", sha)
        notes.assert_called_once_with(base, sha, require_summary=False)
        self.assertIn(f"[Compare](https://github.com/tlhc/amesh/compare/{base}...{sha})\n\n---\n\n", body)

    def test_missing_archive_keeps_release_private(self):
        sha = "a" * 40
        with tempfile.TemporaryDirectory() as output, patch.multiple(
            release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT
        ) as github:
            github["run"].return_value = sha
            github["tag_target"].return_value = sha
            github["releases"].return_value = []
            with self.assertRaisesRegex(ValueError, "Missing build artifact"):
                release.publish("v0.1.99", sha, pathlib.Path(output))
            github["api"].assert_not_called()

    def test_lower_number_on_a_different_history_cannot_publish(self):
        previous, sha = "a" * 40, "b" * 40
        for newer, prerelease, tag in (("v0.1.500", False, "v0.1.3"), ("v0.1.12-rc.2", True, "v0.1.12-rc.1"),
                                       ("v0.1.12", False, "v0.1.12-rc.3")):
            published = {"tag_name": newer, "draft": False, "prerelease": prerelease}
            with self.subTest(newer=newer, tag=tag), \
                 patch.object(release, "run", side_effect=[sha, previous]), \
                 patch.object(release, "tag_target", return_value=sha), \
                 patch.object(release, "releases", return_value=[published]), \
                 patch.object(release.subprocess, "run") as git, \
                 patch.object(release, "asset_files",
                              side_effect=AssertionError("unexpected asset preparation")) as assets:
                git.return_value.returncode = 1
                with self.assertRaisesRegex(ValueError, "bump the version in Cargo.toml"):
                    release.publish(tag, sha, pathlib.Path("."))
                git.assert_called_once_with(["git", "merge-base", "--is-ancestor", sha, previous])
                assets.assert_not_called()

    def test_publish_requires_the_pushed_tag(self):
        sha = "a" * 40
        for target in (None, "c" * 40):
            with self.subTest(target=target), patch.multiple(
                release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT, asset_files=DEFAULT
            ) as github:
                github["run"].return_value = sha
                github["tag_target"].return_value = target
                github["releases"].return_value = []
                github["asset_files"].side_effect = AssertionError("unexpected asset preparation")
                with self.assertRaisesRegex(ValueError, f"must point to {sha}"):
                    release.publish("v0.1.99", sha, pathlib.Path("."))
                github["api"].assert_not_called()

    def test_tag_removed_during_upload_blocks_publication(self):
        sha, tag = "a" * 40, "v0.1.99"
        draft = {"id": 7, "tag_name": tag, "draft": True, "prerelease": False, "assets": []}
        with tempfile.TemporaryDirectory() as output, patch.multiple(
            release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT,
            upload_asset=DEFAULT, release_body=DEFAULT
        ) as github:
            write_archives(pathlib.Path(output), tag)
            github["run"].return_value = sha
            github["tag_target"].side_effect = [sha, None, None]
            github["releases"].return_value = []
            github["release_body"].return_value = "notes"
            github["upload_asset"].side_effect = lambda entry, path: entry["assets"].append(
                {"name": path.name, "state": "uploaded",
                 "digest": "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()})
            github["api"].return_value = draft
            with self.assertRaisesRegex(ValueError, "changed while preparing the draft"):
                release.publish(tag, sha, pathlib.Path(output))
            self.assertFalse([call for call in github["api"].call_args_list if call.args[1:2] == ("PATCH",)])

    def test_publish_resumes_draft_by_id_and_keeps_newer_latest(self):
        sha = "a" * 40
        tag = "v0.1.99"
        draft = {"id": 7, "tag_name": tag, "draft": True, "prerelease": False,
                 "target_commitish": "main", "assets": []}
        newer = {"tag_name": "v0.1.100", "draft": False, "prerelease": False}
        with tempfile.TemporaryDirectory() as output, patch.multiple(
            release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT,
            upload_asset=DEFAULT
        ) as github:
            directory = pathlib.Path(output)
            for os in ("linux", "macos"):
                for arch in ("x86_64", "arm64"):
                    (directory / f"amesh-{tag}-{os}-{arch}.tar.gz").write_bytes(b"archive")
            (directory / f"amesh-{tag}-windows-x86_64.zip").write_bytes(b"archive")
            archive = directory / f"amesh-{tag}-linux-x86_64.tar.gz"

            def asset(path):
                return {"name": path.name, "state": "uploaded",
                        "digest": "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()}

            draft["assets"].append(asset(archive))
            github["run"].side_effect = [sha, "b" * 40]
            github["tag_target"].return_value = sha
            github["releases"].return_value = [draft, newer]
            github["api"].return_value = draft
            github["upload_asset"].side_effect = lambda entry, path: entry["assets"].append(asset(path))
            with patch.object(release.subprocess, "run") as git:
                git.return_value.returncode = 0
                release.publish(tag, sha, directory)
            self.assertEqual(github["upload_asset"].call_count, 7)
            github["api"].assert_called_with("releases/7", "PATCH", draft=False, prerelease=False,
                                             make_latest="false")

    def test_release_assets_carry_both_installers_for_their_tag(self):
        with tempfile.TemporaryDirectory() as output:
            directory = pathlib.Path(output)
            write_archives(directory, "v0.1.12-rc.1")
            files = release.asset_files("v0.1.12-rc.1", directory)
            scripts = {path.name: path.read_text() for path in files if path.name.startswith("install.")}
        self.assertEqual(sorted(scripts), ["install.ps1", "install.sh"])
        for name, text in scripts.items():
            with self.subTest(name=name):
                self.assertIn("v0.1.12-rc.1", text)
                self.assertNotIn("@AMESH_RELEASE_TAG@", text)

    def test_missing_asset_digest_is_checked_from_downloaded_bytes(self):
        with patch.object(release.subprocess, "check_output", return_value=b"archive") as download:
            digest = release.asset_digest({"id": 42, "digest": None})
        self.assertEqual(digest, "sha256:" + hashlib.sha256(b"archive").hexdigest())
        self.assertTrue(download.call_args.args[0][-1].endswith("/assets/42"))

    def test_a_prerelease_is_published_as_a_prerelease_and_never_latest(self):
        sha = "a" * 40
        for tag, earlier, prerelease, latest in (
            ("v0.1.12-rc.1", [], True, "false"),
            ("v0.1.12", [{"tag_name": "v0.1.13-rc.1", "draft": False, "prerelease": True}], False, "true"),
        ):
            draft = {"id": 9, "tag_name": tag, "draft": True, "prerelease": prerelease,
                     "target_commitish": sha, "assets": []}

            def api(path, method="GET", **data):
                if method == "GET":
                    return {**draft, "prerelease": not prerelease}
                return draft if method == "POST" else None

            def asset(path):
                return {"name": path.name, "state": "uploaded",
                        "digest": "sha256:" + hashlib.sha256(path.read_bytes()).hexdigest()}

            with self.subTest(tag=tag), tempfile.TemporaryDirectory() as output, patch.multiple(
                release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT,
                upload_asset=DEFAULT, release_body=DEFAULT
            ) as github, patch.object(release.subprocess, "run") as git:
                write_archives(pathlib.Path(output), tag)
                git.return_value.returncode = 0
                github["run"].side_effect = [sha, "c" * 40]
                github["tag_target"].return_value = sha
                github["releases"].return_value = earlier
                github["api"].side_effect = api
                github["release_body"].return_value = "notes"
                github["upload_asset"].side_effect = lambda entry, path: entry["assets"].append(asset(path))
                release.publish(tag, sha, pathlib.Path(output))
                created = [call for call in github["api"].call_args_list if call.args[1:2] == ("POST",)]
                self.assertEqual(created[0].kwargs["prerelease"], prerelease)
                github["api"].assert_called_with("releases/9", "PATCH", draft=False,
                                                 prerelease=prerelease, make_latest=latest)

    def test_the_prerelease_flag_must_match_an_existing_release(self):
        sha = "a" * 40
        for tag, flag in (("v0.1.12-rc.1", False), ("v0.1.12", True)):
            for is_draft in (True, False):
                entry = {"id": 9, "tag_name": tag, "draft": is_draft, "prerelease": flag,
                         "target_commitish": sha, "assets": []}
                with self.subTest(tag=tag, draft=is_draft), patch.multiple(
                    release, run=DEFAULT, tag_target=DEFAULT, releases=DEFAULT, api=DEFAULT,
                    asset_files=DEFAULT
                ) as github:
                    github["run"].return_value = sha
                    github["tag_target"].return_value = None if is_draft else sha
                    github["releases"].return_value = [entry]
                    github["asset_files"].side_effect = AssertionError("unexpected asset preparation")
                    with self.assertRaisesRegex(ValueError, "prerelease"):
                        release.publish(tag, sha, pathlib.Path("."))
                    github["api"].assert_not_called()

    def test_every_release_installs_the_latest_installer(self):
        sha = "b" * 40
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "tlhc/amesh"}), \
             patch.object(release, "notes", return_value=("Summary.", "摘要。")):
            for tag in ("v0.1.12-rc.1", "v0.1.12"):
                with self.subTest(tag=tag):
                    body = release.release_body([], tag, sha, windows=True)
                    self.assertIn("releases/latest/download/install.sh | sh", body)
                    self.assertIn("releases/latest/download/install.ps1 | iex", body)
                    self.assertNotIn("releases/download/", body)

    def test_backfill_regenerates_a_published_prerelease(self):
        sha = "b" * 40
        entry = {"id": 7, "tag_name": "v0.1.12-rc.1", "draft": False, "prerelease": True,
                 "body": "Old notes", "assets": []}
        with patch.object(release, "releases", return_value=[entry]), \
             patch.object(release, "tag_target", return_value=sha), \
             patch.object(release, "release_body", return_value="New notes") as body, \
             patch.object(release, "api", return_value=entry) as api:
            release.backfill("v0.1.12-rc.1")
        body.assert_called_once_with([entry], "v0.1.12-rc.1", sha, require_summary=True, windows=False)
        api.assert_called_with("releases/7", "PATCH", body="New notes")


def write_archives(directory, tag):
    for os_name in ("linux", "macos"):
        for arch in ("x86_64", "arm64"):
            (directory / f"amesh-{tag}-{os_name}-{arch}.tar.gz").write_bytes(b"archive")
    (directory / f"amesh-{tag}-windows-x86_64.zip").write_bytes(b"archive")


if __name__ == "__main__":
    unittest.main()
