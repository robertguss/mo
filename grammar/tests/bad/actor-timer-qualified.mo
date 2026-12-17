# error: unexpected capitalized name
durable actor Counter
  every 1.minute Other.tick
end
