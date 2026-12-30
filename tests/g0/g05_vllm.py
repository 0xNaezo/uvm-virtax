"""G0.5: greedy tokens from vLLM, natively and through the shim. Token hashes must match."""
import hashlib, os, socket, time
from vllm import LLM, SamplingParams

if __name__ == "__main__":
    t = time.time()
    llm = LLM(os.environ.get("MODEL", "Qwen/Qwen3-0.6B"), dtype="float16", enforce_eager=True, max_model_len=2048,
              kv_cache_memory_bytes=2 << 30, seed=0)
    print("load %.1f s" % (time.time() - t))
    prompts = ["The capital of Ukraine is", "Copy-on-write means", "def fib(n):", "GPU memory is"]
    sp = SamplingParams(temperature=0, max_tokens=128, ignore_eos=True)
    llm.generate(prompts[:1], sp, use_tqdm=False)
    if os.environ.get("SWAP"):  # as in g05_torch.py
        with socket.create_connection(("127.0.0.1", int(os.environ["SWAP"]))) as s:
            print(s.makefile().read(), end="")
    t = time.time(); out = llm.generate(prompts, sp, use_tqdm=False); dt = time.time() - t
    ids = [o.outputs[0].token_ids for o in out]
    print("tokens sha256", hashlib.sha256(repr([list(i) for i in ids]).encode()).hexdigest()[:16], "%.0f tok/s" % (512 / dt))
    print(repr(out[0].outputs[0].text[:60]))
