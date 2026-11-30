-- text.lua: Pareto-core text transformation, movement, and editing commands (docs/context.md §2.2, §4.3)

local function forward_word_end(p)
    local _, w_end = buffer.word_range(p, false)
    return w_end or buffer.len()
end

local function backward_word_start(p)
    local w_start = buffer.word_range(p, true)
    return w_start or 0
end

-- forward-word: move point forward to end of next word
command("forward-word", function()
    local p = buffer.point()
    buffer.set_point(forward_word_end(p))
end)

-- backward-word: move point backward to start of previous word
command("backward-word", function()
    local p = buffer.point()
    buffer.set_point(backward_word_start(p))
end)

-- beginning-of-buffer: move point to beginning of buffer (M-<)
command("beginning-of-buffer", function()
    buffer.set_point(0)
end)

-- end-of-buffer: move point to end of buffer (M->)
command("end-of-buffer", function()
    buffer.set_point(buffer.len())
end)

-- kill-word: kill from point to end of word (M-d)
command("kill-word", function()
    local p = buffer.point()
    local w_end = forward_word_end(p)
    if w_end > p then
        buffer.kill(p, w_end)
    end
end)

-- backward-kill-word: kill from start of word to point (M-DEL)
command("backward-kill-word", function()
    local p = buffer.point()
    local w_start = backward_word_start(p)
    if p > w_start then
        buffer.kill(w_start, p)
    end
end)

-- kill-line: kill to end of line, or the newline when already at the end (C-k)
command("kill-line", function()
    local p = buffer.point()
    local le = buffer.line_end(p)
    local e = (le == p and p < buffer.len()) and (p + 1) or le
    if p < e then
        buffer.kill(p, e)
    end
end)

-- These operations make one native call without copying document text into Lua.
command("upcase-word", function() buffer.transform_word_case("up") end)
command("downcase-word", function() buffer.transform_word_case("down") end)
command("capitalize-word", function() buffer.transform_word_case("cap") end)
command("fill-paragraph", function() buffer.fill_paragraph() end)
command("comment-dwim", function() buffer.comment_dwim() end)

local function mark_whole_buffer()
    buffer.set_point(0)
    buffer.set_mark(buffer.len())
    message("Mark set")
end

command("mark-whole-buffer", mark_whole_buffer)

-- exchange-point-and-mark: swap point and mark, reactivating mark
command("exchange-point-and-mark", function()
    local m = buffer.mark()
    if not m then
        message("No mark set in this buffer")
        return
    end
    local p = buffer.point()
    buffer.set_mark(p)
    buffer.set_point(m)
end)
