-- An example mTrak plugin. Copy it, change it, and restart mTrak to try it. It shows up as
-- "Velocity set" when you add an effect to an instrument. The guide is docs/PLUGINS.md.
--
-- It sets the velocity of the notes that go through it. Map the Amount to a CC in the effect's
-- CC mapping dialog to play the velocity from a knob or fader, or from the pattern's CC commands.

plugin = { type = "midi_effect", name = "Velocity set" }

-- The settings the effect shows in its dialog. Their names, in lower case with _ for spaces,
-- are the keys of the `params` table that `process` gets. A number from 0 to 255 with the
-- "percent" label is shown as a percentage.
function params()
  return {
    { name = "Amount", kind = "number", min = 0, max = 255, default = 255, label = "percent" },
    { name = "Bipolar", kind = "toggle", default = 0 },
  }
end

-- Called for every message on the instrument's channel. Return a message, a list of messages,
-- or nothing to drop it.
function process(msg, params)
  -- note offs, and note ons with no velocity, which are note offs too, stay as they are
  if msg.type ~= "note_on" or msg.velocity == 0 then
    return msg
  end

  local amount = params.amount / 255
  local velocity
  if params.bipolar then
    -- 50% leaves the velocity alone, 0% takes half of the range off it and 100% adds half
    velocity = msg.velocity + (amount - 0.5) * 127
  else
    velocity = amount * 127
  end

  -- never 0, which would turn the note into a note off
  msg.velocity = math.max(1, math.min(127, math.floor(velocity + 0.5)))
  return msg
end
