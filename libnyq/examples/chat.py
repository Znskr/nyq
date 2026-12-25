"""A chat in the terminal.

    pip install ./libnyq/python
    python libnyq/examples/chat.py [FOLDER]

Ctrl+C stops an answer; an empty line leaves.
"""

import sys

import nyq


def allow(request):
    print(f"\n[{request.tool}] {request.detail}")
    return input("Allow? [y/N] ").strip().lower() == "y"


def show(turn):
    for event in turn:
        if event.type == "text_delta":
            print(event.text, end="", flush=True)
        elif event.type == "tool_start":
            print(f"\n- {event.name} {event.input}")
        elif event.type == "notice":
            print(f"\n({event.text})")
    usage = turn.result().usage
    print(f"\n[{usage.input_tokens} in, {usage.output_tokens} out]" if usage else "")


with nyq.Agent(cwd=sys.argv[1] if len(sys.argv) > 1 else ".", on_permission=allow) as agent:
    session = agent.session()
    while text := input("> ").strip():
        turn = session.prompt(text)
        try:
            show(turn)
        except KeyboardInterrupt:
            turn.cancel()
            print("\nStopped.")
        except nyq.NyqError as error:
            print(f"\n{error} ({error.code})")
