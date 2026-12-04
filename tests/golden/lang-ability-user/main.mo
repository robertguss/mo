module Main
use Shapes{Summary, Label, Box}
use Shapes as S

struct Metric
  name: Text
  base: Int
end

fn summarize(m: Metric) : Text
  "metric:#{m.name}"
end

fn score(m: Metric, bonus: Int) : Int
  m.base + bonus
end

fn format_summary[Item](item: Item, bonus: Int) : Text where Item: Summary
  "#{item.summarize} => #{Summary.score(item, bonus)} / #{S.Summary.score(item, bonus + 1)}"
end

fn main(console: Console)
  label = Label(title: "urgent", weight: 3)
  metric = Metric(name: "latency", base: 10)
  boxed = Box(tag: "top", val: label)
  console.print(format_summary(label, 2))
  console.print(format_summary(metric, 5))
  console.print(format_summary(boxed, 1))
  labels = [Label(title: "a", weight: 1), Label(title: "b", weight: 2)]
  console.print("#{labels.map(Summary.summarize)}")
end
