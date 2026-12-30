"""G0.5: the same small transformer training with real CUDA libraries and through the shim.
Prints a hash of the loss curve and of the final weights: both runs must match bit for bit."""
import hashlib, os, socket, struct, time, torch, torch.nn as nn

def swap():
    """Have the executor sleep and wake in a new process, see crates/executor/examples/stub.rs"""
    if os.environ.get("SWAP"):
        torch.cuda.synchronize()
        with socket.create_connection(("127.0.0.1", int(os.environ["SWAP"]))) as s:
            print(s.makefile().read(), end="")

torch.manual_seed(0)
torch.use_deterministic_algorithms(True)
d, vocab, seq, batch = 512, 4096, 128, 32
emb = nn.Embedding(vocab, d).cuda()
body = nn.TransformerEncoder(nn.TransformerEncoderLayer(d, 8, 2048, dropout=0.0, batch_first=True), 4, enable_nested_tensor=False).cuda()
head = nn.Linear(d, vocab).cuda()
params = [*emb.parameters(), *body.parameters(), *head.parameters()]
opt = torch.optim.AdamW(params, lr=1e-4)
g = torch.Generator().manual_seed(1)
losses, t0 = [], None
for step in range(60):
    if step == 10:
        torch.cuda.synchronize(); t0 = time.time()
    if step in (5, 30):
        swap()
    x = torch.randint(vocab, (batch, seq), generator=g).cuda()
    loss = nn.functional.cross_entropy(head(body(emb(x))).flatten(0, 1), x.flatten())
    opt.zero_grad(); loss.backward(); opt.step()
    losses.append(loss.item())
torch.cuda.synchronize()
dt = (time.time() - t0) / 50
h = hashlib.sha256()
for p in params:
    h.update(p.detach().cpu().numpy().tobytes())
print("torch", torch.__version__, torch.cuda.get_device_name(0))
print("loss first %.6f last %.6f" % (losses[0], losses[-1]))
print("loss sha256", hashlib.sha256(struct.pack("60d", *losses)).hexdigest()[:16], "weights sha256", h.hexdigest()[:16])
print("step %.1f ms" % (dt * 1000))
