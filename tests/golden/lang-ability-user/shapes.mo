module Shapes
expose Summary, Label(..), Box(..), summarize, score

ability Summary
  fn summarize(self: Self) : Text
  fn score(self: Self, bonus: Int) : Int
end

struct Label
  title: Text
  weight: Int
end

fn summarize(label: Label) : Text
  "label(#{label.title})"
end

fn score(label: Label, bonus: Int) : Int
  label.weight + bonus
end

struct Box(Val)
  tag: Text
  val: Val
end

fn summarize[Val](box: Box(Val)) : Text where Val: Summary
  "box[#{box.tag}=#{box.val.summarize}]"
end

fn score[Val](box: Box(Val), bonus: Int) : Int where Val: Summary
  box.val.score(bonus) * 2
end
