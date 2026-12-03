# Write a tiny llama-architecture GGUF with random weights (about 460 KB).
# It produces gibberish but exercises the full download, load and generate
# path of a node, so the end-to-end test needs no network access.
#   pip install gguf numpy && python3 make-tiny-gguf.py out.gguf
import sys, numpy as np, gguf
out = sys.argv[1]
V, E, H, L, F, C = 259, 64, 4, 2, 128, 2048
w = gguf.GGUFWriter(out, "llama")
w.add_name("jw-swarm-e2e-tiny")
w.add_context_length(C); w.add_embedding_length(E); w.add_block_count(L)
w.add_feed_forward_length(F); w.add_head_count(H); w.add_head_count_kv(H)
w.add_layer_norm_rms_eps(1e-5); w.add_rope_dimension_count(E // H)
w.add_tokenizer_model("llama")
toks = ["<unk>", "<s>", "</s>"] + [f"<0x{i:02X}>" for i in range(256)]
types = [2, 3, 3] + [6] * 256
w.add_token_list(toks); w.add_token_scores([0.0] * V); w.add_token_types(types)
w.add_bos_token_id(1); w.add_eos_token_id(2); w.add_unk_token_id(0)
rng = np.random.default_rng(0)
r = lambda *s: (rng.standard_normal(s) * 0.02).astype(np.float32)
w.add_tensor("token_embd.weight", r(V, E))
w.add_tensor("output_norm.weight", np.ones(E, np.float32))
w.add_tensor("output.weight", r(V, E))
for i in range(L):
    p = f"blk.{i}."
    w.add_tensor(p + "attn_norm.weight", np.ones(E, np.float32))
    for n in ("attn_q", "attn_k", "attn_v", "attn_output"):
        w.add_tensor(p + n + ".weight", r(E, E))
    w.add_tensor(p + "ffn_norm.weight", np.ones(E, np.float32))
    w.add_tensor(p + "ffn_gate.weight", r(F, E))
    w.add_tensor(p + "ffn_up.weight", r(F, E))
    w.add_tensor(p + "ffn_down.weight", r(E, F))
w.write_header_to_file(); w.write_kv_data_to_file(); w.write_tensors_to_file(); w.close()
