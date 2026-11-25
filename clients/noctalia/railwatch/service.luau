--!nonstrict
local last = 0
local snapshot = nil
local rawSeries = {}
local previous = nil
local previousSession = nil
local function normalizedSeries()
    local peak = 100
    for _, watts in ipairs(rawSeries) do
        if watts > peak then peak = watts end
    end
    local ceiling = peak * 1.1
    local scaled = {}
    for _, watts in ipairs(rawSeries) do
        table.insert(scaled, math.min(1, math.max(0, watts / ceiling)))
    end
    return scaled
end
local function publish(line)
    local event = noctalia.json.decode(line)
    if type(event) ~= "table" then return end
    if event.kind == "snapshot" then
        snapshot = event.data
        last = os.time()
        local t = snapshot.snapshot.telemetry
        if snapshot.stale then
            if #rawSeries > 0 then
                rawSeries = {}
                noctalia.state.set("railwatch.series", {})
            end
            previousSession = nil
            previous = nil
        elseif t ~= nil then
            local session = tostring(t.session_id)
            local key = session .. ":" .. tostring(t.sequence)
            if session ~= previousSession then
                rawSeries = {}
                previousSession = session
                previous = nil
            end
            if key ~= previous then
                table.insert(rawSeries, (tonumber(t.power_uw) or 0) / 1000000)
                if #rawSeries > 180 then table.remove(rawSeries, 1) end
                previous = key
                noctalia.state.set("railwatch.series", normalizedSeries())
            end
        end
        noctalia.state.set("railwatch.snapshot", snapshot)
        noctalia.state.set("railwatch.error", nil)
    elseif event.kind == "history" then
        noctalia.state.set("railwatch.history", event)
        noctalia.state.set("railwatch.history-error", nil)
    elseif event.kind == "history_error" then
        noctalia.state.set("railwatch.history-error", event.message)
    elseif event.kind == "offline" then
        noctalia.state.set("railwatch.error", event.message)
        if #rawSeries > 0 then
            rawSeries = {}
            noctalia.state.set("railwatch.series", {})
        end
        previousSession = nil
        previous = nil
        if snapshot then snapshot.stale = true; noctalia.state.set("railwatch.snapshot", snapshot) end
    end
end
if not noctalia.runStream("railwatch plugin-stream", publish) then
    noctalia.state.set("railwatch.error", "Could not start the PSU monitor")
end
function update()
    noctalia.setUpdateInterval(1000)
    if os.time() - last > 5 and snapshot and not snapshot.stale then
        snapshot.stale = true
        if #rawSeries > 0 then
            rawSeries = {}
            noctalia.state.set("railwatch.series", {})
        end
        previousSession = nil
        previous = nil
        noctalia.state.set("railwatch.snapshot", snapshot)
        noctalia.state.set("railwatch.error", "Monitoring interrupted. Readings are frozen.")
    end
end
