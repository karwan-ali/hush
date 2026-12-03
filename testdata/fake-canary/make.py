"""Build a tiny stand-in for Canary 1B v2's ONNX export, for the tests.

It has the real model's inputs and outputs (names, types, ranks and the
growing decoder memory) but no network: the encoder averages the features,
and the decoder answers with a fixed token sequence, indexed by how many
tokens it has seen so far. That exercises the feature input, the prompt, the
memory hand-over, the end-of-text stop and the detokenising.

Run with the `onnx` package: python make.py
"""

from pathlib import Path

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper

HERE = Path(__file__).parent
LAYERS, WIDTH, EMB = 2, 4, 8

# Token ids follow vocab.txt. Ten prompt tokens, then "Hej, allihop." and the
# end of text.
VOCAB = [
    "<unk>", "<|endoftext|>", "▁", "<|startofcontext|>", "<|startoftranscript|>",
    "<|emo:undefined|>", "<|sv|>", "<|en|>", "<|pnc|>", "<|noitn|>", "<|notimestamp|>",
    "<|nodiarize|>", "▁Hej", ",", "▁allihop", ".",
]
ANSWER = [12, 13, 14, 15, 1]
SCRIPT = np.array([0] * 10 + ANSWER + [1] * 8, dtype=np.int64)


def encoder():
    nodes = [
        # [1, 128, T] -> [1, T, 128] -> first EMB bands: [1, T, EMB]
        helper.make_node("Transpose", ["audio_signal"], ["t"], perm=[0, 2, 1]),
        helper.make_node("Slice", ["t", "s0", "s1", "s2"], ["encoder_embeddings"]),
        helper.make_node("Shape", ["encoder_embeddings"], ["shape"]),
        helper.make_node("Slice", ["shape", "z", "two"], ["bt"]),
        helper.make_node("ConstantOfShape", ["bt"], ["encoder_mask"], value=helper.make_tensor("one", TensorProto.INT64, [1], [1])),
    ]
    inits = [
        numpy_helper.from_array(np.array([0], np.int64), "s0"),
        numpy_helper.from_array(np.array([EMB], np.int64), "s1"),
        numpy_helper.from_array(np.array([2], np.int64), "s2"),
        numpy_helper.from_array(np.array([0], np.int64), "z"),
        numpy_helper.from_array(np.array([2], np.int64), "two"),
    ]
    graph = helper.make_graph(
        nodes,
        "encoder",
        [
            helper.make_tensor_value_info("audio_signal", TensorProto.FLOAT, [1, 128, "T"]),
            helper.make_tensor_value_info("length", TensorProto.INT64, [1]),
        ],
        [
            helper.make_tensor_value_info("encoder_embeddings", TensorProto.FLOAT, [1, "T", EMB]),
            helper.make_tensor_value_info("encoder_mask", TensorProto.INT64, [1, "T"]),
        ],
        inits,
    )
    return helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)])


def decoder():
    nodes = [
        # How many tokens so far: memory length + new tokens.
        helper.make_node("Shape", ["decoder_mems"], ["mshape"]),
        helper.make_node("Gather", ["mshape", "i2"], ["seen"], axis=0),
        helper.make_node("Shape", ["input_ids"], ["ishape"]),
        helper.make_node("Gather", ["ishape", "i1"], ["new"], axis=0),
        helper.make_node("Add", ["seen", "new"], ["total"]),
        helper.make_node("Unsqueeze", ["total", "z"], ["total_1d"]),
        helper.make_node("Gather", ["script", "total_1d"], ["token"], axis=0),
        helper.make_node("OneHot", ["token", "depth", "values"], ["hot"]),
        # [1, V] -> [1, n, V]
        helper.make_node("Unsqueeze", ["new", "z"], ["new_1d"]),
        helper.make_node("Concat", ["one", "new_1d", "depth"], ["lshape"], axis=0),
        helper.make_node("Expand", ["hot", "lshape"], ["logits"]),
        # Memory grows by the new tokens.
        helper.make_node("Concat", ["layers_b", "new_1d", "width"], ["zshape"], axis=0),
        helper.make_node("ConstantOfShape", ["zshape"], ["zeros"], value=helper.make_tensor("zero", TensorProto.FLOAT, [1], [0.0])),
        helper.make_node("Concat", ["decoder_mems", "zeros"], ["decoder_hidden_states"], axis=2),
    ]
    inits = [
        numpy_helper.from_array(SCRIPT, "script"),
        numpy_helper.from_array(np.array(2, np.int64), "i2"),
        numpy_helper.from_array(np.array(1, np.int64), "i1"),
        numpy_helper.from_array(np.array([len(VOCAB)], np.int64), "depth"),
        numpy_helper.from_array(np.array([-10.0, 10.0], np.float32), "values"),
        numpy_helper.from_array(np.array([1], np.int64), "one"),
        numpy_helper.from_array(np.array([0], np.int64), "z"),
        numpy_helper.from_array(np.array([LAYERS, 1], np.int64), "layers_b"),
        numpy_helper.from_array(np.array([WIDTH], np.int64), "width"),
    ]
    graph = helper.make_graph(
        nodes,
        "decoder",
        [
            helper.make_tensor_value_info("input_ids", TensorProto.INT64, [1, "n"]),
            helper.make_tensor_value_info("encoder_embeddings", TensorProto.FLOAT, [1, "T", EMB]),
            helper.make_tensor_value_info("encoder_mask", TensorProto.INT64, [1, "T"]),
            helper.make_tensor_value_info("decoder_mems", TensorProto.FLOAT, [LAYERS, 1, "S", WIDTH]),
        ],
        [
            helper.make_tensor_value_info("logits", TensorProto.FLOAT, [1, "n", len(VOCAB)]),
            helper.make_tensor_value_info("decoder_hidden_states", TensorProto.FLOAT, [LAYERS, 1, "S2", WIDTH]),
        ],
        inits,
    )
    return helper.make_model(graph, opset_imports=[helper.make_opsetid("", 17)])


if __name__ == "__main__":
    for name, model in [("encoder-model.onnx", encoder()), ("decoder-model.onnx", decoder())]:
        model.ir_version = 8
        onnx.checker.check_model(model)
        onnx.save(model, HERE / name)
    (HERE / "vocab.txt").write_text("".join(f"{t} {i}\n" for i, t in enumerate(VOCAB)), encoding="utf-8")
    (HERE / "complete.txt").write_text("encoder-model.onnx\ndecoder-model.onnx\nvocab.txt", encoding="utf-8")
