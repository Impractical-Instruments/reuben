## A game's one value and the music that follows it. What `tension` does is the instrument's:
## reuben/tension.json.
extends VBoxContainer


func _ready() -> void:
	$Tension.value = $Score.get("parameters/tension")
	$Tension.value_changed.connect(func(to: float) -> void: $Score.set("parameters/tension", to))
	$Play.toggled.connect(func(on: bool) -> void:
		if on:
			$Score.play()
		else:
			$Score.stop())
