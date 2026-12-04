// All system headers precede bridge-only aliases. The vendored source copy
// is rewritten directly, so these macros never modify libc++ declarations.
#include <algorithm>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <mutex>
#include <stdexcept>
#include <string>
#include <vector>
#include "munrel-scribe-symbols.h"
#include "llama.h"

namespace {
constexpr size_t max_text_bytes = 1024 * 1024;
constexpr uint32_t max_context_tokens = 16384;
constexpr uint32_t max_output_tokens = 4096;
using abort_fn = bool (*)(void *);
struct engine {
    llama_model * model = nullptr;
    llama_context * context = nullptr;
    const llama_vocab * vocab = nullptr;
    ~engine() {
        if (context) llama_free(context);
        if (model) llama_model_free(model);
    }
};
void quiet_log(ggml_log_level, const char *, void *) {}
void message(char ** destination, const char * text) noexcept {
    if (!destination) return;
    const auto length = std::strlen(text);
    auto * result = static_cast<char *>(std::malloc(length + 1));
    if (!result) return;
    std::memcpy(result, text, length + 1);
    *destination = result;
}
int failure(char ** error, const char * text, int code = 1) noexcept {
    message(error, text);
    return code;
}
std::vector<llama_token> tokenize(engine * state, const char * text, size_t length) {
    if (!text || length == 0 || length > max_text_bytes) throw std::runtime_error("Invalid prompt length");
    // Exact Qwen3 nonthinking prompt is constructed by the caller.
    // Never inject BOS/EOS; recognize the prompt's explicit control tokens.
    const auto needed = llama_tokenize(state->vocab, text, static_cast<int32_t>(length), nullptr, 0, false, true);
    if (needed >= 0 || needed == INT32_MIN) throw std::runtime_error("Unable to size prompt tokens");
    std::vector<llama_token> result(static_cast<size_t>(-needed));
    const auto count = llama_tokenize(state->vocab, text, static_cast<int32_t>(length), result.data(), static_cast<int32_t>(result.size()), false, true);
    if (count < 1 || static_cast<size_t>(count) > result.size()) throw std::runtime_error("Unable to tokenize prompt");
    result.resize(static_cast<size_t>(count));
    return result;
}
struct abort_scope {
    llama_context * context;
    explicit abort_scope(llama_context * ctx, abort_fn callback, void * data) : context(ctx) {
        llama_set_abort_callback(context, callback, data);
    }
    ~abort_scope() {
        // CPU decode is synchronous, and synchronize also guards a future
        // asynchronous upstream implementation from retaining a Rust pointer.
        llama_synchronize(context);
        llama_set_abort_callback(context, nullptr, nullptr);
    }
};
}

extern "C" int munrel_scribe_ios_engine_load(const char * path, uint32_t context_size, void ** output, char ** error) noexcept {
    if (output) *output = nullptr;
    if (error) *error = nullptr;
    if (!path || !output || context_size < 512 || context_size > max_context_tokens)
        return failure(error, "Invalid local Scribe context size or model path");
    try {
        static std::once_flag initialized;
        std::call_once(initialized, [] { llama_log_set(quiet_log, nullptr); llama_backend_init(); });
        auto state = std::make_unique<engine>();
        auto model_params = llama_model_default_params();
        model_params.n_gpu_layers = 0;
        model_params.use_mmap = true;
        model_params.use_mlock = false;
        state->model = llama_model_load_from_file(path, model_params);
        if (!state->model) return failure(error, "Unable to load the local Scribe GGUF model");
        char architecture[64] = {};
        if (llama_model_meta_val_str(state->model, "general.architecture", architecture, sizeof(architecture)) < 1
            || std::strcmp(architecture, "qwen3") != 0 || llama_model_n_params(state->model) > 1000000000ULL)
            return failure(error, "Local Scribe requires a Qwen3 model below one billion parameters");
        auto context_params = llama_context_default_params();
        context_params.n_ctx = context_size;
        context_params.n_batch = 256;
        context_params.n_ubatch = 128;
        context_params.n_threads = 2;
        context_params.n_threads_batch = 2;
        context_params.offload_kqv = false;
        context_params.flash_attn = false;
        context_params.no_perf = true;
        state->context = llama_init_from_model(state->model, context_params);
        if (!state->context) return failure(error, "Unable to allocate the local Scribe context");
        state->vocab = llama_model_get_vocab(state->model);
        if (!state->vocab) return failure(error, "The local Scribe model has no tokenizer");
        *output = state.release();
        return 0;
    } catch (...) { return failure(error, "Local Scribe model initialization failed"); }
}

extern "C" void munrel_scribe_ios_engine_free(void * raw) noexcept { delete static_cast<engine *>(raw); }
extern "C" void munrel_scribe_ios_bytes_free(void * bytes) noexcept { std::free(bytes); }

extern "C" int munrel_scribe_ios_token_count(void * raw, const char * text, size_t length, uint32_t * output, char ** error) noexcept {
    if (error) *error = nullptr;
    if (!raw || !output) return failure(error, "Invalid local Scribe tokenizer request");
    try { *output = static_cast<uint32_t>(tokenize(static_cast<engine *>(raw), text, length).size()); return 0; }
    catch (...) { return failure(error, "Local Scribe tokenization failed"); }
}

extern "C" int munrel_scribe_ios_generate(void * raw, const char * prompt, size_t length, uint32_t max_tokens,
    abort_fn should_abort, void * abort_data, char ** output, size_t * output_length, char ** error) noexcept {
    if (output) *output = nullptr;
    if (output_length) *output_length = 0;
    if (error) *error = nullptr;
    if (!raw || !output || !output_length || !should_abort || max_tokens == 0 || max_tokens > max_output_tokens)
        return failure(error, "Invalid local Scribe generation bounds");
    try {
        if (should_abort(abort_data)) return failure(error, "Local Scribe was interrupted", 3);
        auto * state = static_cast<engine *>(raw);
        auto tokens = tokenize(state, prompt, length);
        if (tokens.size() + max_tokens > llama_n_ctx(state->context))
            return failure(error, "Prompt and output budget exceed the local Scribe context");
        llama_kv_cache_clear(state->context);
        abort_scope abort(state->context, should_abort, abort_data);
        for (size_t offset = 0; offset < tokens.size(); offset += 256) {
            if (should_abort(abort_data)) return failure(error, "Local Scribe was interrupted", 3);
            const auto count = static_cast<int32_t>(std::min<size_t>(256, tokens.size() - offset));
            if (llama_decode(state->context, llama_batch_get_one(tokens.data() + offset, count)) != 0)
                return failure(error, "Local Scribe prompt evaluation failed", should_abort(abort_data) ? 3 : 2);
        }
        std::unique_ptr<llama_sampler, decltype(&llama_sampler_free)> sampler(llama_sampler_init_greedy(), llama_sampler_free);
        if (!sampler) return failure(error, "Unable to create the local Scribe sampler");
        std::string result;
        for (uint32_t generated = 0; ; ++generated) {
            if (should_abort(abort_data)) return failure(error, "Local Scribe was interrupted", 3);
            auto token = llama_sampler_sample(sampler.get(), state->context, -1);
            if (llama_vocab_is_eog(state->vocab, token)) {
                *output = static_cast<char *>(std::malloc(result.size() + 1));
                if (!*output) return failure(error, "Unable to allocate the local Scribe result");
                std::memcpy(*output, result.data(), result.size());
                *output_length = result.size();
                return 0;
            }
            // Exhaustion is an error, never a seemingly successful truncation.
            if (generated == max_tokens) return failure(error, "Local Scribe output token budget exhausted", 4);
            char small[256];
            auto count = llama_token_to_piece(state->vocab, token, small, sizeof(small), 0, false);
            if (count >= 0) result.append(small, static_cast<size_t>(count));
            else {
                if (count == INT32_MIN || -count > static_cast<int32_t>(max_text_bytes))
                    return failure(error, "Local Scribe token piece is too large");
                std::vector<char> piece(static_cast<size_t>(-count));
                count = llama_token_to_piece(state->vocab, token, piece.data(), static_cast<int32_t>(piece.size()), 0, false);
                if (count < 0 || static_cast<size_t>(count) > piece.size()) return failure(error, "Local Scribe token decoding failed");
                result.append(piece.data(), static_cast<size_t>(count));
            }
            if (result.size() > max_text_bytes) return failure(error, "Local Scribe result exceeds its byte budget");
            if (llama_decode(state->context, llama_batch_get_one(&token, 1)) != 0)
                return failure(error, "Local Scribe token evaluation failed", should_abort(abort_data) ? 3 : 2);
        }
    } catch (...) { return failure(error, "Local Scribe inference failed"); }
}
