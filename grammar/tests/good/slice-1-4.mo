## Multi-char generics, explicit `fn [...]` params, `else:` match catch-alls, and `ability` declarations.
module Shop.Abilities
expose Summary, Box(..), box_summary
use Shop.Labels

ability Summary
  fn summarize(self: Self) : Text
  fn weight(self: Self, bonus: Int) : Int
end

struct Box(Key, Val)
  key: Key
  val: Val
end

fn summarize(b: Box(Key, Val)) : Text where Key: Text, Val: Summary
  "#{b.key}: #{b.val.summarize()}"
end

fn weight(b: Box(Key, Val), bonus: Int) : Int where Key: Equal, Val: Summary
  b.val.weight(bonus)
end

fn box_summary[Key, Val](b: Box(Key, Val), fallback: Text) : Text
  where Key: Equal + Text, Val: Summary
  case b.val.weight(0)
    0: fallback
    else: b.summarize()
  end
end

fn classify[Item](item: Item, flag?: Bool) : Text where Item: Summary + Labels.Badge
  case flag?
    true: item.summarize()
    else: "none"
  end
end
