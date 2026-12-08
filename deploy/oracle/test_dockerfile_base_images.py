import re
import unittest
from pathlib import Path


DEPLOY = Path(__file__).resolve().parents[1]
SHA256_REFERENCE = re.compile(r"\A[^@]+@sha256:[0-9a-f]{64}\Z")


class DockerfileBaseImages(unittest.TestCase):
    def test_external_from_images_are_pinned(self):
        dockerfiles = sorted(
            path for path in DEPLOY.rglob("*")
            if path.is_file() and "Dockerfile" in path.name.split(".")
        )
        self.assertTrue(dockerfiles, "No deploy Dockerfiles found")
        for path in dockerfiles:
            aliases = set()
            instruction = ""
            for line_number, raw_line in enumerate(path.read_text().splitlines(), 1):
                line = raw_line.rstrip()
                if not line or line.lstrip().startswith("#"):
                    continue
                if not instruction:
                    start_line = line_number
                if line.endswith("\\"):
                    instruction += line[:-1]
                    continue

                command, *arguments = (instruction + line).split()
                instruction = ""
                if command.lower() != "from":
                    continue
                if arguments[0].startswith("--platform="):
                    arguments = arguments[1:]
                image, *alias = arguments
                with self.subTest(file=path.relative_to(DEPLOY), line=start_line):
                    # scratch is Docker's empty base and has no registry digest.
                    if image != "scratch" and image.lower() not in aliases:
                        self.assertRegex(
                            image, SHA256_REFERENCE,
                            f"FROM {image} must use a SHA-256 digest",
                        )
                if len(alias) == 2 and alias[0].lower() == "as":
                    aliases.add(alias[1].lower())


if __name__ == "__main__":
    unittest.main()
