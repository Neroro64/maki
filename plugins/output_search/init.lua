local function answer(text, err)
  if not text then
    return { llm_output = "error: " .. tostring(err), is_error = true }
  end
  return { llm_output = text }
end

maki.api.register_tool({
  name = "output_search",
  kind = "search",
  description = [[Read or search a tool output that was stored because it was too large to keep inline.

- ref: out_03 for one stored output, omit to search them all, or "list" to list them.
- query: keyword search ranked by BM25. Set regex=true for a regular expression with context.
- offset and limit: read lines of one ref, default 80 lines.
- Results are capped at 8 KiB.]],
  schema = {
    type = "object",
    properties = {
      ref = { type = "string", description = "Stored output id such as out_03, or \"list\"." },
      query = { type = "string", description = "Keyword query, or regex when regex is true." },
      regex = { type = "boolean", description = "Treat query as a regular expression, default false." },
      offset = { type = "integer", minimum = 1, description = "1-based first line when reading a ref." },
      limit = { type = "integer", minimum = 1, description = "Max lines returned, default 80." },
    },
  },
  handler = function(input, ctx)
    local text, err = maki.output.search({
      session = ctx:session_id(),
      ref = input.ref,
      query = input.query,
      regex = input.regex,
      offset = input.offset,
      limit = input.limit,
    })
    return answer(text, err)
  end,
})
