import json
import os
import sys

sys.path.insert(0, os.environ["WORKDIR"])

CASES = {
    "Hello, World": "hello-world",
    "  --Déjà vu?!  ": "deja-vu",
    "10 Things (I Hate)": "10-things-i-hate",
    "": "untitled",
    "!!!": "untitled",
    "a" * 50: "a" * 40,
    "one two three four five six seven eight nine ten": "one-two-three-four-five-six-seven-eight",
    "a" * 40 + " b": "a" * 40,
}


def main():
    try:
        from slug import slugify

        for text, wanted in CASES.items():
            actual = slugify(text)
            assert actual == wanted, f"slugify({text!r}) is {actual!r}, expected {wanted!r}"
        reward = 1
    except Exception as error:
        print(f"{type(error).__name__}: {error}")
        reward = 0
    with open(os.environ["REWARD_PATH"], "w") as file:
        json.dump({"reward": reward}, file)


main()
