"""The Python OpenAI client, against the same deployment.

Kept deliberately small: it exercises what a Python script actually does — stream a
completion, read the usage chunk, print one JSON line for the parent suite.

    OPENAI_BASE_URL=http://localhost:8080/v1 OPENAI_API_KEY=sk_… python3 python_client.py
"""
import json
import os
import sys

try:
    from openai import OpenAI
except ModuleNotFoundError:
    # the parent reports this as "skipped", not as a failure
    sys.stderr.write("ModuleNotFoundError: No module named 'openai'\n")
    sys.exit(3)


def main() -> int:
    client = OpenAI(
        base_url=os.environ["OPENAI_BASE_URL"],
        api_key=os.environ["OPENAI_API_KEY"],
    )
    model = os.environ.get("OPENAI_MODEL", "mock")

    text = ""
    finish = None
    usage = None
    stream = client.chat.completions.create(
        model=model,
        messages=[{"role": "user", "content": "Say hello in one short sentence."}],
        stream=True,
        stream_options={"include_usage": True},
    )
    for chunk in stream:
        if chunk.choices and chunk.choices[0].delta.content:
            text += chunk.choices[0].delta.content
        if chunk.choices and chunk.choices[0].finish_reason:
            finish = chunk.choices[0].finish_reason
        chunk_usage = chunk.usage
        if chunk_usage is not None:
            usage = {
                "prompt": chunk_usage.prompt_tokens,
                "completion": chunk_usage.completion_tokens,
            }

    print(
        json.dumps(
            {
                "client": "openai-python",
                "ok": bool(text) and finish is not None and usage is not None,
                "chars": len(text),
                "finish": finish,
                "usage": usage,
            }
        )
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
